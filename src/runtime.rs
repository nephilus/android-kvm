use std::future::Future;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use input_capture::{CaptureEvent, InputCapture, Position};
use input_event::scancode::Linux;
use input_event::{
  BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
};
use tracing::{debug, info, warn};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::aoa::UsbAoa;
use crate::config::Config;
use crate::edge::Edge;
use crate::hid::{HidControl, HidTransport, MouseButton};
use crate::scrcpy::shell_words;
use crate::scrcpy_control::{
  ScrcpyServerControl, ScrcpyServerOptions, adb_command, adb_connect, ensure_success,
};

const ANDROID_CAPTURE_HANDLE: u64 = 1;
const STAY_AWAKE_SETTING: &str = "stay_on_while_plugged_in";
const STAY_AWAKE_WHILE_USB_CONNECTED: &str = "2";

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
enum Mode {
  Usb,
  Wired,
  Wireless,
}

#[derive(Debug, Default, clap::Args)]
pub struct DaemonOptions {
  /// usb: USB AOA (default with [usb-aoa]); wired: USB ADB; wireless: Wi-Fi ADB.
  #[arg(long, value_enum, env = "ANDROID_KVM_MODE")]
  mode: Option<Mode>,
  /// Publish the selected mode and active transport for a local status bar.
  #[arg(long, env = "ANDROID_KVM_STATUS_FILE")]
  status_file: Option<std::path::PathBuf>,
}

pub struct Runtime {
  config: Config,
  options: DaemonOptions,
}

impl Runtime {
  pub fn new(mut config: Config, mut options: DaemonOptions) -> Result<Self> {
    if options.mode.is_none() && config.usb_aoa.is_some() {
      options.mode = Some(Mode::Usb);
    } else if options.mode.is_none() && config.wired_serial.is_some() {
      bail!("select --mode wired or --mode wireless for an ADB-only phone");
    }
    match options.mode {
      Some(Mode::Usb) => {
        config
          .usb_aoa
          .as_ref()
          .context("USB AOA requires [usb-aoa]")?;
      }
      Some(Mode::Wired) => {
        let serial = config
          .phone_serial()
          .context("USB ADB requires a pinned USB serial")?;
        if serial.is_empty()
          || serial.contains(':')
          || serial.ends_with("._tcp")
          || serial.starts_with("emulator-")
          || serial.contains(char::is_whitespace)
        {
          bail!("USB ADB requires a physical device serial, not a network or emulator target");
        }
        // All ADB consumers, including audio and display detection, use this serial.
        config.scrcpy.serial = Some(serial.to_string());
        config.network_address = None;
      }
      Some(Mode::Wireless) => {
        let address = config
          .network_address
          .as_deref()
          .context("Wireless ADB requires network-address")?;
        if config.effective_serial() != Some(address) {
          bail!("scrcpy.serial must not override network-address in wireless mode");
        }
      }
      None => {}
    }
    config.clipboard &= matches!(options.mode, Some(Mode::Wired | Mode::Wireless));
    // Audio is itself an ADB client. In selectable modes it may run only
    // for the duration of an actual scrcpy session, never for USB AOA.
    if options.mode.is_some() {
      config.audio_always_on = false;
    }
    Ok(Self { config, options })
  }

  pub fn command_preview(&self) -> String {
    let config = &self.config;
    if self.options.mode == Some(Mode::Usb)
      && let Some(usb) = &config.usb_aoa
    {
      return format!(
        "# USB AOA keyboard and mouse (vendor {:04x}, serial pinned, {}x{})",
        usb.vendor_id, usb.width, usb.height
      );
    }
    let mut commands = vec![ScrcpyServerControl::command_preview(self.server_options())];

    if let Some((binary, args)) = audio_command_parts(config) {
      let words = std::iter::once(binary.as_str()).chain(args.iter().map(String::as_str));
      commands.push(shell_words(words));
    }

    commands.join("\n")
  }

  fn server_options(&self) -> ScrcpyServerOptions<'_> {
    ScrcpyServerOptions {
      adb: &self.config.adb_binary,
      serial: self.config.effective_serial(),
      scrcpy_binary: &self.config.scrcpy.binary,
      server_path: self.config.scrcpy_server_path.as_deref(),
      port: self.config.control_port,
      power_on: self.config.power_on_on_connect,
      clipboard: self.config.clipboard,
    }
  }

  fn publish_status(&self, active: Option<&str>) {
    let Some(path) = &self.options.status_file else {
      return;
    };
    let mode = match self.options.mode {
      Some(Mode::Usb) => "usb",
      Some(Mode::Wired) => "wired",
      Some(Mode::Wireless) => "wireless",
      None => "adb",
    };
    let status = match active {
      Some(transport) => format!("{mode} {transport}"),
      None => mode.to_owned(),
    };
    if let Err(error) = std::fs::write(path, status) {
      warn!(%error, "could not publish KVM status");
    }
  }

  pub fn run(&self) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .context("failed to create runtime")?;
    let local = tokio::task::LocalSet::new();

    local.block_on(&runtime, self.run_async())
  }

  async fn run_async(&self) -> Result<()> {
    let mut capture = InputCapture::new(None, Arc::new(Mutex::new(None)))
      .await
      .context("failed to create lan-mouse input capture backend")?;
    let result = self.watch_edge(&mut capture).await;
    if let Some(path) = &self.options.status_file {
      let _ = std::fs::remove_file(path);
    }
    // libei requires async termination before drop, even on setup errors.
    let shutdown = capture
      .terminate()
      .await
      .context("failed to terminate input capture");
    result.and(shutdown)
  }

  async fn watch_edge(&self, capture: &mut InputCapture) -> Result<()> {
    capture
      .create(
        ANDROID_CAPTURE_HANDLE,
        to_capture_position(self.config.android_edge),
      )
      .await
      .context("failed to create Android edge capture")?;

    info!(
      edge = ?self.config.android_edge,
      mode = ?self.options.mode,
      help = host_capture_help(),
      "watching Android edge"
    );
    self.publish_status(None);

    let run = self.run_capture_loop(capture, || self.start_android_focus());
    // AOA devices outlive the USB handle. Drop the session on service stop,
    // even when the user stops the daemon while Android has focus.
    #[cfg(unix)]
    {
      use tokio::signal::unix::{SignalKind, signal};
      let mut terminate = signal(SignalKind::terminate())?;
      tokio::select! {
        result = run => result,
        _ = terminate.recv() => Ok(()),
        result = tokio::signal::ctrl_c() => result.context("failed to listen for Ctrl+C"),
      }
    }
    #[cfg(not(unix))]
    run.await
  }

  async fn run_capture_loop<C, S, Start, StartFuture, CaptureError>(
    &self,
    capture: &mut C,
    mut start_android_focus: Start,
  ) -> Result<()>
  where
    C: CaptureRuntime<CaptureError> + Unpin,
    S: FocusSession,
    Start: FnMut() -> StartFuture,
    StartFuture: Future<Output = Result<S>>,
    CaptureError: std::error::Error + Send + Sync + 'static,
  {
    // The widget owns a private server. Never restrict a user's shared ADB
    // server to one device. Only wireless service names need mDNS discovery.
    let private_usb =
      self.options.mode == Some(Mode::Wired) && std::env::var_os("ADB_SERVER_SOCKET").is_some();
    let discover = self.options.mode == Some(Mode::Wireless)
      && self
        .config
        .network_address
        .as_deref()
        .is_some_and(|s| s.ends_with("._adb-tls-connect._tcp"));
    if private_usb || discover {
      let mut adb = tokio::process::Command::new(&self.config.adb_binary);
      if private_usb {
        adb
          .env("ADB_MDNS", "0")
          .args(["--one-device", self.config.phone_serial().unwrap()]);
      }
      let status = adb.arg("start-server").kill_on_drop(true).status().await?;
      ensure_success(status, "adb start-server")?;
    }
    let _runtime_audio = if self.config.audio_always_on {
      self.start_audio()?.map(AudioSession::new)
    } else {
      None
    };
    let mut active: Option<S> = None;
    let mut pending_activation = None;
    let mut activation_deadline = tokio::time::Instant::now();

    loop {
      tokio::select! {
        // A device removal takes precedence over any queued input.
        biased;
        _ = async {
          if let Some(session) = active.as_mut() {
            session.disconnected().await;
          }
        }, if active.is_some() => {
          info!("Android disconnected; returning to host");
          self.release_to_host(&mut active, capture).await?;
        }
        event = capture.next() => {
          let Some(event) = event else {
            break;
          };
          let (handle, event) = event.context("input capture failed")?;
          if handle != ANDROID_CAPTURE_HANDLE {
            continue;
          }

          if let CaptureEvent::Input(input) = event && let Some(session) = active.as_mut() {
            let release = match input {
              Event::Pointer(pointer) => self.handle_pointer_event(session, pointer),
              Event::Keyboard(KeyboardEvent::Key { state: 1, .. }) if capture.release_requested() => Ok(true),
              Event::Keyboard(key) => self.handle_keyboard_event(session, key).await.map(|()| false),
            };
            if release.unwrap_or_else(|error| {
              warn!(error = %format!("{error:#}"), "Android input lost; returning to host");
              true
            }) {
              self.release_to_host(&mut active, capture).await?;
            }
            continue;
          }

          match event {
            CaptureEvent::Begin if active.is_none() && pending_activation.is_none() => {
              activation_deadline = tokio::time::Instant::now() + Duration::from_millis(750);
              pending_activation = Some(SwipeActivation::new(
                self.config.android_edge,
                self.config.activation_pixels,
              ));
              info!(
                edge = ?self.config.android_edge,
                activation_pixels = self.config.activation_pixels,
                "Android edge armed; keep swiping through the edge to activate",
              );
            }
            CaptureEvent::Input(Event::Pointer(pointer_event)) => {
              if let Some(activation) = pending_activation.as_mut() {
                match activation.update(pointer_event) {
                  SwipeActivationDecision::Activate => {
                    let entry = activation.entry_motion(pointer_event);
                    pending_activation = None;
                    let start = async {
                      let mut session = start_android_focus().await?;
                      let (dx, dy) = session.pointer_mut().home();
                      session.move_mouse(dx, dy)?;
                      // Let Android's velocity tracker forget the homing burst.
                      tokio::time::sleep(Duration::from_millis(75)).await;
                      self.handle_pointer_event(&mut session, entry)?;
                      Ok::<_, anyhow::Error>(session)
                    };
                    match start.await {
                      Ok(session) => {
                        self.publish_status(Some(session.transport()));
                        active = Some(session);
                        self.log_focus_change(FocusTarget::Android);
                      }
                      Err(error) => {
                        capture.release_capture().await?;
                        warn!(error = %format!("{error:#}"), "could not switch to Android; staying on host");
                      }
                    }
                  }
                  SwipeActivationDecision::Release => {
                    pending_activation = None;
                    capture.release_capture().await?;
                    self.log_focus_change(FocusTarget::Host);
                  }
                  SwipeActivationDecision::Wait => {}
                }
              }
            }
            CaptureEvent::Input(Event::Keyboard(keyboard_event)) => {
              let pressed = matches!(keyboard_event, KeyboardEvent::Key { state: 1, .. });
              if pressed && pending_activation.take().is_some() {
                capture.release_capture().await?;
              }
            }
            CaptureEvent::Begin => {}
          }
        }
        _ = tokio::time::sleep_until(activation_deadline), if pending_activation.is_some() => {
          pending_activation = None;
          capture.release_capture().await?;
        }
      }
    }

    Ok(())
  }

  async fn start_android_focus(&self) -> Result<ActiveSession> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if self.options.mode == Some(Mode::Usb) {
      let usb = self
        .config
        .usb_aoa
        .as_ref()
        .context("missing USB AOA target")?;
      let control = UsbAoa::open(usb)?;
      let bounds = VirtualAndroidBounds {
        width: usb.width,
        height: usb.height,
      };
      return Ok(ActiveSession {
        control: HidControl::new(Transport::UsbAoa(control)),
        pointer: VirtualAndroidPointer::new(
          self.config.android_edge,
          bounds,
          self.config.release_pixels,
        ),
        audio: None,
        stay_awake: None,
      });
    }
    self.start_adb_focus().await
  }

  async fn start_adb_focus(&self) -> Result<ActiveSession> {
    if let Some(address) = self.config.network_address.as_deref() {
      let connect = adb_connect(&self.config.adb_binary, address);
      if self.options.mode.is_some() {
        // Don't hold the desktop captive for a DNS/TCP timeout on a hotspot.
        tokio::time::timeout(Duration::from_secs(2), connect)
          .await
          .context("wireless ADB connection timed out")??;
      } else {
        connect.await?;
      }
    }
    let serial = self.config.effective_serial();
    // A wireless address may have been reassigned to a different paired phone.
    // Verify before power changes, server upload, input or clipboard access.
    if let Some(expected) = self.config.phone_serial() {
      let mut query = tokio::process::Command::from(adb_command(&self.config.adb_binary, serial));
      let output = tokio::time::timeout(
        Duration::from_secs(2),
        query
          .args(["shell", "getprop", "ro.serialno"])
          .kill_on_drop(true)
          .output(),
      )
      .await
      .context("phone identity check timed out")??;
      if !output.status.success() || output.stdout.trim_ascii() != expected.as_bytes() {
        bail!(
          "ADB endpoint did not match the selected phone; check the connection and debugging authorization"
        );
      }
    }
    let stay_awake = if self.config.keep_awake_while_connected {
      Some(StayAwakeGuard::enable(Box::new(AdbDeviceSettings::new(
        &self.config.adb_binary,
        serial,
      )))?)
    } else {
      None
    };
    let control = ScrcpyServerControl::start(self.server_options())?;
    let audio = if self.config.audio_always_on {
      None
    } else {
      self.start_audio()?.map(AudioSession::new)
    };

    info!("using scrcpy over ADB");
    Ok(ActiveSession {
      audio,
      control: HidControl::new(Transport::Scrcpy(control)),
      pointer: VirtualAndroidPointer::new(
        self.config.android_edge,
        self.android_geometry()?,
        self.config.release_pixels,
      ),
      stay_awake,
    })
  }

  async fn release_to_host<C, S, CaptureError>(
    &self,
    active: &mut Option<S>,
    capture: &mut C,
  ) -> Result<()>
  where
    C: CaptureRuntime<CaptureError>,
    S: FocusSession,
    CaptureError: std::error::Error + Send + Sync + 'static,
  {
    capture.release_capture().await?;
    if let Some(session) = active.take() {
      session.stop()?;
    }
    self.publish_status(None);
    self.log_focus_change(FocusTarget::Host);
    Ok(())
  }

  fn start_audio(&self) -> Result<Option<Child>> {
    let Some((binary, args)) = audio_command_parts(&self.config) else {
      return Ok(None);
    };

    let mut command = Command::new(&binary);
    command.args(args);
    debug!(binary, "starting scrcpy audio process");

    command
      .spawn()
      .map(Some)
      .with_context(|| format!("failed to start audio with {binary}"))
  }

  fn log_focus_change(&self, focus: FocusTarget) {
    info!(focus = focus.as_str(), "focus changed");
  }

  fn handle_pointer_event<S: FocusSession>(
    &self,
    session: &mut S,
    pointer_event: PointerEvent,
  ) -> Result<bool> {
    match pointer_event {
      PointerEvent::Motion { dx, dy, .. } => {
        // Android already orients a relative mouse to the active screen. Its
        // acceleration affects edge tracking, not the deltas sent to HID.
        let pointer = session.pointer_mut();
        let (dx, dy) = pointer.motion(dx, dy, self.config.pointer_scale);
        let gain = self.config.android_pointer_gain;
        if pointer.update(
          (dx as f32 * gain).round() as i32,
          (dy as f32 * gain).round() as i32,
        ) {
          return Ok(true);
        }
        session.move_mouse(dx, dy)?;
      }
      PointerEvent::Button { button, state, .. } => {
        if let Some(button) = to_mouse_button(button) {
          session.set_mouse_button(button, state != 0)?;
        }
      }
      PointerEvent::Axis { axis, value, .. } => {
        // One Wayland wheel notch is typically 15 continuous scroll units.
        let (h, v) = session.pointer_mut().scroll(axis, value * (120.0 / 15.0));
        session.scroll_mouse(h, v)?;
      }
      PointerEvent::AxisDiscrete120 { axis, value } => {
        let (h, v) = session.pointer_mut().scroll(axis, f64::from(value));
        session.scroll_mouse(h, v)?;
      }
    }

    Ok(false)
  }

  async fn handle_keyboard_event<S: FocusSession>(
    &self,
    session: &mut S,
    keyboard_event: KeyboardEvent,
  ) -> Result<()> {
    if let KeyboardEvent::Key { key, state, .. } = keyboard_event {
      session.set_key(key, state != 0).await?;
    }

    Ok(())
  }

  fn android_geometry(&self) -> Result<VirtualAndroidBounds> {
    let bounds = if let (Some(width), Some(height)) =
      (self.config.android_width, self.config.android_height)
    {
      VirtualAndroidBounds { width, height }
    } else {
      discover_android_geometry(&self.config.adb_binary, self.config.effective_serial())
        .unwrap_or_else(|error| {
          warn!(%error, "could not discover Android display size; using fallback bounds");
          VirtualAndroidBounds {
            width: DEFAULT_ANDROID_WIDTH,
            height: DEFAULT_ANDROID_HEIGHT,
          }
        })
    };

    let release_pixels = i32::try_from(self.config.release_pixels)
      .context("release-pixels is too large for Android geometry")?;
    if release_pixels >= bounds.width || release_pixels >= bounds.height {
      bail!("release-pixels must be smaller than the Android display dimensions");
    }
    Ok(bounds)
  }
}

trait CaptureRuntime<E>:
  futures_util::Stream<Item = std::result::Result<(u64, CaptureEvent), E>>
{
  fn release_requested(&self) -> bool;
  fn release_capture(&mut self) -> impl Future<Output = Result<()>> + '_;
}

impl CaptureRuntime<input_capture::CaptureError> for InputCapture {
  fn release_requested(&self) -> bool {
    self.keys_pressed(&[Linux::KeyLeftCtrl, Linux::KeyLeftAlt, Linux::KeyEsc])
  }

  async fn release_capture(&mut self) -> Result<()> {
    self.release().await.context("failed to release capture")
  }
}

trait FocusSession {
  fn transport(&self) -> &'static str;

  fn pointer_mut(&mut self) -> &mut VirtualAndroidPointer;

  fn move_mouse(&mut self, dx: i32, dy: i32) -> Result<()>;

  fn set_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<()>;

  fn scroll_mouse(&mut self, hscroll: i32, vscroll: i32) -> Result<()>;

  async fn set_key(&mut self, linux_key: u32, pressed: bool) -> Result<()>;

  async fn disconnected(&mut self) {
    std::future::pending().await
  }

  fn stop(self) -> Result<()>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FocusTarget {
  Android,
  Host,
}

impl FocusTarget {
  fn as_str(self) -> &'static str {
    match self {
      Self::Android => "android",
      Self::Host => "host",
    }
  }
}

enum Transport {
  Scrcpy(ScrcpyServerControl),
  #[cfg(any(target_os = "linux", target_os = "macos"))]
  UsbAoa(UsbAoa),
}

impl HidTransport for Transport {
  fn send_report(&mut self, id: u16, data: &[u8]) -> Result<()> {
    match self {
      Self::Scrcpy(server) => server.send_report(id, data),
      #[cfg(any(target_os = "linux", target_os = "macos"))]
      Self::UsbAoa(usb) => usb.send_report(id, data),
    }
  }
}

struct ActiveSession {
  audio: Option<AudioSession>,
  control: HidControl<Transport>,
  pointer: VirtualAndroidPointer,
  stay_awake: Option<StayAwakeGuard>,
}

trait DeviceSettings {
  fn get_global_setting(&self, name: &str) -> Result<Option<String>>;

  fn put_global_setting(&self, name: &str, value: &str) -> Result<()>;

  fn delete_global_setting(&self, name: &str) -> Result<()>;
}

struct AdbDeviceSettings {
  adb: String,
  serial: Option<String>,
}

impl AdbDeviceSettings {
  fn new(adb: &str, serial: Option<&str>) -> Self {
    Self {
      adb: adb.to_string(),
      serial: serial.map(str::to_string),
    }
  }
}

impl DeviceSettings for AdbDeviceSettings {
  fn get_global_setting(&self, name: &str) -> Result<Option<String>> {
    let output = adb_command(&self.adb, self.serial.as_deref())
      .args(["shell", "settings", "get", "global", name])
      .output()
      .with_context(|| format!("failed to read Android global setting {name}"))?;
    ensure_success(output.status, "adb shell settings get global")?;

    let value = String::from_utf8(output.stdout)
      .context("Android settings output was not UTF-8")?
      .trim()
      .to_string();
    if value == "null" {
      Ok(None)
    } else {
      Ok(Some(value))
    }
  }

  fn put_global_setting(&self, name: &str, value: &str) -> Result<()> {
    ensure_success(
      adb_command(&self.adb, self.serial.as_deref())
        .args(["shell", "settings", "put", "global", name, value])
        .status()
        .with_context(|| format!("failed to write Android global setting {name}"))?,
      "adb shell settings put global",
    )
  }

  fn delete_global_setting(&self, name: &str) -> Result<()> {
    ensure_success(
      adb_command(&self.adb, self.serial.as_deref())
        .args(["shell", "settings", "delete", "global", name])
        .status()
        .with_context(|| format!("failed to delete Android global setting {name}"))?,
      "adb shell settings delete global",
    )
  }
}

struct StayAwakeGuard {
  settings: Box<dyn DeviceSettings>,
  previous_value: Option<String>,
  restored: bool,
}

impl StayAwakeGuard {
  fn enable(settings: Box<dyn DeviceSettings>) -> Result<Self> {
    let previous_value = settings.get_global_setting(STAY_AWAKE_SETTING)?;
    settings.put_global_setting(STAY_AWAKE_SETTING, STAY_AWAKE_WHILE_USB_CONNECTED)?;

    Ok(Self {
      settings,
      previous_value,
      restored: false,
    })
  }

  fn restore(&mut self) -> Result<()> {
    if self.restored {
      return Ok(());
    }

    if let Some(previous_value) = &self.previous_value {
      self
        .settings
        .put_global_setting(STAY_AWAKE_SETTING, previous_value)?;
    } else {
      self.settings.delete_global_setting(STAY_AWAKE_SETTING)?;
    }
    self.restored = true;
    Ok(())
  }
}

impl Drop for StayAwakeGuard {
  fn drop(&mut self) {
    if let Err(e) = self.restore() {
      debug!(error = %e, "failed to restore Android stay-awake setting");
    }
  }
}

impl FocusSession for ActiveSession {
  fn transport(&self) -> &'static str {
    match self.control.transport {
      Transport::Scrcpy(_) => "adb",
      #[cfg(any(target_os = "linux", target_os = "macos"))]
      Transport::UsbAoa(_) => "usb",
    }
  }

  fn pointer_mut(&mut self) -> &mut VirtualAndroidPointer {
    &mut self.pointer
  }

  fn move_mouse(&mut self, dx: i32, dy: i32) -> Result<()> {
    self.control.move_mouse(dx, dy)
  }

  fn set_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
    self.control.set_mouse_button(button, pressed)
  }

  fn scroll_mouse(&mut self, hscroll: i32, vscroll: i32) -> Result<()> {
    self.control.scroll_mouse(hscroll, vscroll)
  }

  async fn set_key(&mut self, linux_key: u32, pressed: bool) -> Result<()> {
    if pressed
      && linux_key == Linux::KeyV as u32
      && self.control.ctrl_only()
      && let Transport::Scrcpy(server) = &mut self.control.transport
      && !server.before_paste().await?
    {
      return Ok(());
    }
    self.control.set_key(linux_key, pressed)
  }

  async fn disconnected(&mut self) {
    match &mut self.control.transport {
      Transport::Scrcpy(server) => server.disconnected().await,
      #[cfg(any(target_os = "linux", target_os = "macos"))]
      Transport::UsbAoa(usb) => usb.disconnected().await,
    }
  }

  fn stop(self) -> Result<()> {
    drop(self.audio);
    drop(self.control);
    if let Some(mut stay_awake) = self.stay_awake {
      stay_awake.restore()?;
    }
    Ok(())
  }
}

struct AudioSession {
  child: Child,
}

impl AudioSession {
  fn new(child: Child) -> Self {
    Self { child }
  }
}

impl Drop for AudioSession {
  fn drop(&mut self) {
    if let Err(e) = self.child.kill() {
      debug!(error = %e, "failed to kill audio scrcpy process");
    }
    if let Err(e) = self.child.wait() {
      debug!(error = %e, "failed to wait for audio scrcpy process");
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SwipeActivationDecision {
  Wait,
  Activate,
  Release,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SwipeActivation {
  edge: Edge,
  threshold: i32,
  outward_pixels: i32,
}

impl SwipeActivation {
  fn new(edge: Edge, activation_pixels: u32) -> Self {
    Self {
      edge,
      threshold: (activation_pixels as i32).max(1),
      outward_pixels: 0,
    }
  }

  fn update(&mut self, pointer_event: PointerEvent) -> SwipeActivationDecision {
    let PointerEvent::Motion { dx, dy, .. } = pointer_event else {
      return SwipeActivationDecision::Release;
    };

    let motion = outward_motion(self.edge, dx, dy);
    if motion < 0 {
      return SwipeActivationDecision::Release;
    }
    self.outward_pixels += motion;
    if self.outward_pixels >= self.threshold {
      SwipeActivationDecision::Activate
    } else {
      SwipeActivationDecision::Wait
    }
  }

  // Forward the full swipe, not just the final (possibly sub-threshold)
  // event, so an immediate reversal can cross the release edge.
  fn entry_motion(&self, mut event: PointerEvent) -> PointerEvent {
    if let PointerEvent::Motion { dx, dy, .. } = &mut event {
      let distance = f64::from(self.outward_pixels);
      match self.edge {
        Edge::Right => *dx = distance,
        Edge::Left => *dx = -distance,
        Edge::Bottom => *dy = distance,
        Edge::Top => *dy = -distance,
      }
    }
    event
  }
}

fn outward_motion(edge: Edge, dx: f64, dy: f64) -> i32 {
  let motion = match edge {
    Edge::Left => -dx,
    Edge::Right => dx,
    Edge::Top => -dy,
    Edge::Bottom => dy,
  };

  motion.round() as i32
}

fn audio_command_parts(config: &Config) -> Option<(String, Vec<String>)> {
  if !config.scrcpy.audio_enabled {
    return None;
  }

  let mut args = Vec::new();
  if let Some(serial) = config.effective_serial() {
    args.push("--serial".to_string());
    args.push(serial.to_string());
  }
  args.extend([
    "--no-video".to_string(),
    "--no-window".to_string(),
    "--no-control".to_string(),
    format!("--audio-buffer={}", config.scrcpy.audio_buffer_ms),
  ]);
  args.extend(config.scrcpy.extra_args.clone());

  Some((config.scrcpy.binary.clone(), args))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct VirtualAndroidBounds {
  width: i32,
  height: i32,
}

const DEFAULT_ANDROID_WIDTH: i32 = 1080;
const DEFAULT_ANDROID_HEIGHT: i32 = 2400;

#[derive(Debug)]
struct VirtualAndroidPointer {
  edge: Edge,
  bounds: VirtualAndroidBounds,
  release_pixels: i32,
  x: i32,
  y: i32,
  motion_remainder: [f64; 2],
  scroll_remainder: [f64; 2],
  release_armed: bool,
}

impl VirtualAndroidPointer {
  fn new(edge: Edge, bounds: VirtualAndroidBounds, release_pixels: u32) -> Self {
    let release_pixels = release_pixels as i32;
    let (x, y) = entry_position(edge, bounds, release_pixels);

    Self {
      edge,
      bounds,
      release_pixels,
      x,
      y,
      motion_remainder: [0.0; 2],
      scroll_remainder: [0.0; 2],
      release_armed: false,
    }
  }

  fn motion(&mut self, dx: f64, dy: f64, scale: f32) -> (i32, i32) {
    let x = self.motion_remainder[0] + dx * f64::from(scale);
    let y = self.motion_remainder[1] + dy * f64::from(scale);
    let dx = x.round_ties_even();
    let dy = y.round_ties_even();
    self.motion_remainder = [x - dx, y - dy];
    (dx as i32, dy as i32)
  }

  fn scroll(&mut self, axis: u8, delta120: f64) -> (i32, i32) {
    let Some(remainder) = self.scroll_remainder.get_mut(usize::from(axis)) else {
      return (0, 0);
    };
    *remainder += delta120;
    let ticks = (*remainder / 120.0) as i32;
    *remainder -= f64::from(ticks) * 120.0;
    // Wayland positive Y scrolls down, HID positive wheel scrolls up.
    if axis == 0 { (0, -ticks) } else { (ticks, 0) }
  }

  fn update(&mut self, dx: i32, dy: i32) -> bool {
    self.x = (self.x + dx).clamp(0, self.bounds.width - 1);
    self.y = (self.y + dy).clamp(0, self.bounds.height - 1);

    if self.is_interior() {
      self.release_armed = true;
    }

    self.release_armed && self.is_at_host_edge()
  }

  fn is_interior(&self) -> bool {
    match self.edge {
      Edge::Left => self.x < self.bounds.width - self.release_pixels,
      Edge::Right => self.x >= self.release_pixels,
      Edge::Top => self.y < self.bounds.height - self.release_pixels,
      Edge::Bottom => self.y >= self.release_pixels,
    }
  }

  fn is_at_host_edge(&self) -> bool {
    match self.edge {
      Edge::Left => self.x >= self.bounds.width - self.release_pixels,
      Edge::Right => self.x < self.release_pixels,
      Edge::Top => self.y >= self.bounds.height - self.release_pixels,
      Edge::Bottom => self.y < self.release_pixels,
    }
  }

  /// Park the entry axis on the host-adjacent edge and return the relative
  /// delta that homes Android's real (relative HID) cursor there.
  ///
  /// A freshly created HID mouse device starts at an Android-chosen position
  /// we can't observe, so forwarding relative motion from there overshoots.
  /// Android clamps the pointer to the display, so an oversized delta lands it
  /// exactly on the edge regardless of its start — a known origin motion can
  /// continue from. The cross axis is left untouched (it does not affect
  /// release-edge detection).
  fn home(&mut self) -> (i32, i32) {
    match self.edge {
      Edge::Right => {
        self.x = 0;
        (-(self.bounds.width), 0)
      }
      Edge::Left => {
        self.x = self.bounds.width - 1;
        (self.bounds.width, 0)
      }
      Edge::Bottom => {
        self.y = 0;
        (0, -(self.bounds.height))
      }
      Edge::Top => {
        self.y = self.bounds.height - 1;
        (0, self.bounds.height)
      }
    }
  }
}

fn discover_android_geometry(adb: &str, serial: Option<&str>) -> Result<VirtualAndroidBounds> {
  let output = adb_command(adb, serial)
    .args(["shell", "dumpsys", "window", "displays"])
    .output()
    .with_context(|| format!("failed to execute {adb} shell dumpsys window displays"))?;
  if output.status.success()
    && let Some(bounds) = parse_window_display_geometry(&String::from_utf8_lossy(&output.stdout))
  {
    return Ok(bounds);
  }

  let output = adb_command(adb, serial)
    .args(["shell", "wm", "size"])
    .output()
    .with_context(|| format!("failed to execute {adb} shell wm size"))?;
  ensure_success(output.status, "adb shell wm size")?;
  parse_wm_size(&String::from_utf8_lossy(&output.stdout))
    .context("failed to parse adb shell wm size output")
}

fn parse_window_display_geometry(output: &str) -> Option<VirtualAndroidBounds> {
  let mut primary = false;
  for line in output.lines().map(str::trim) {
    if let Some(rest) = line.strip_prefix("Display:") {
      primary = rest.split_whitespace().next() == Some("mDisplayId=0");
    } else if primary
      && let Some(size) = line.split_whitespace().find_map(|s| s.strip_prefix("cur="))
    {
      return parse_size(size);
    }
  }
  None
}

fn parse_wm_size(output: &str) -> Option<VirtualAndroidBounds> {
  output
    .lines()
    .find_map(|line| parse_size(line.strip_prefix("Physical size: ")?))
}

fn parse_size(size: &str) -> Option<VirtualAndroidBounds> {
  let (width, height) = size.split_once('x')?;
  let bounds = VirtualAndroidBounds {
    width: width.parse().ok()?,
    height: height.parse().ok()?,
  };
  (bounds.width > 0 && bounds.height > 0).then_some(bounds)
}

fn entry_position(edge: Edge, bounds: VirtualAndroidBounds, release_pixels: i32) -> (i32, i32) {
  match edge {
    Edge::Left => (bounds.width - release_pixels, bounds.height / 2),
    Edge::Right => (release_pixels - 1, bounds.height / 2),
    Edge::Top => (bounds.width / 2, bounds.height - release_pixels),
    Edge::Bottom => (bounds.width / 2, release_pixels - 1),
  }
}

fn host_capture_help() -> &'static str {
  #[cfg(target_os = "macos")]
  {
    "check Accessibility/Input Monitoring permissions and lan-mouse edge conflicts"
  }

  #[cfg(windows)]
  {
    "check Windows input-hook permissions and lan-mouse edge conflicts"
  }

  #[cfg(all(unix, not(target_os = "macos")))]
  {
    "check Wayland/X11 input-capture availability, desktop portal permissions, and lan-mouse edge conflicts"
  }
}

#[cfg(not(any(unix, windows)))]
fn host_capture_help() -> &'static str {
  "check whether lan-mouse has an input-capture backend for this host OS"
}

fn to_capture_position(edge: Edge) -> Position {
  match edge {
    Edge::Left => Position::Left,
    Edge::Right => Position::Right,
    Edge::Top => Position::Top,
    Edge::Bottom => Position::Bottom,
  }
}

fn to_mouse_button(button: u32) -> Option<MouseButton> {
  match button {
    BTN_LEFT => Some(MouseButton::Left),
    BTN_RIGHT => Some(MouseButton::Right),
    BTN_MIDDLE => Some(MouseButton::Middle),
    BTN_BACK => Some(MouseButton::Back),
    BTN_FORWARD => Some(MouseButton::Forward),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use std::cell::{Cell, RefCell};
  use std::collections::VecDeque;
  use std::io;
  use std::pin::Pin;
  use std::rc::Rc;
  use std::task::{Context as TaskContext, Poll};

  use super::*;

  #[test]
  fn maps_edges_to_capture_positions() {
    assert_eq!(to_capture_position(Edge::Left), Position::Left);
    assert_eq!(to_capture_position(Edge::Right), Position::Right);
    assert_eq!(to_capture_position(Edge::Top), Position::Top);
    assert_eq!(to_capture_position(Edge::Bottom), Position::Bottom);
  }

  #[test]
  fn maps_pointer_buttons_to_hid_buttons() {
    assert_eq!(to_mouse_button(BTN_LEFT), Some(MouseButton::Left));
    assert_eq!(to_mouse_button(BTN_RIGHT), Some(MouseButton::Right));
    assert_eq!(to_mouse_button(BTN_MIDDLE), Some(MouseButton::Middle));
  }

  #[test]
  fn builds_audio_only_scrcpy_command_when_audio_is_enabled() {
    let mut config = Config::default();
    config.scrcpy.binary = "scrcpy-test".to_string();
    config.scrcpy.serial = Some("device-1".to_string());
    config.scrcpy.audio_buffer_ms = 250;

    let (binary, args) = audio_command_parts(&config).unwrap();

    assert_eq!(binary, "scrcpy-test");
    assert_eq!(
      args,
      vec![
        "--serial".to_string(),
        "device-1".to_string(),
        "--no-video".to_string(),
        "--no-window".to_string(),
        "--no-control".to_string(),
        "--audio-buffer=250".to_string(),
      ]
    );
  }

  #[test]
  fn dry_run_preview_matches_direct_control_runtime_commands() {
    let config = Config {
      adb_binary: "adb-test".to_string(),
      scrcpy: crate::scrcpy::ScrcpyConfig {
        binary: "scrcpy-test".to_string(),
        serial: Some("device-1".to_string()),
        audio_buffer_ms: 250,
        ..crate::scrcpy::ScrcpyConfig::default()
      },
      ..Config::default()
    };

    let preview = Runtime::new(config, DaemonOptions::default())
      .unwrap()
      .command_preview();

    assert!(preview.contains("adb-test -s device-1 push --sync '<scrcpy-server-from-scrcpy>'"));
    assert!(preview.contains("adb-test -s device-1 reverse 'localabstract:scrcpy_<random-scid>'"));
    assert!(preview.contains("adb-test -s device-1 shell CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server"));
    assert!(preview.contains("video=false audio=false control=true"));
    assert!(preview.contains("power_on=false"));
    assert!(preview.contains(
      "scrcpy-test --serial device-1 --no-video --no-window --no-control --audio-buffer=250"
    ));
    assert!(!preview.contains("--keyboard=uhid"));
    assert!(!preview.contains("--mouse=uhid"));
  }

  #[test]
  fn dry_run_preview_uses_network_address_for_adb_and_audio() {
    let config = Config {
      adb_binary: "adb-test".to_string(),
      network_address: Some("phone.local:5555".to_string()),
      scrcpy: crate::scrcpy::ScrcpyConfig {
        binary: "scrcpy-test".to_string(),
        audio_buffer_ms: 250,
        ..crate::scrcpy::ScrcpyConfig::default()
      },
      ..Config::default()
    };

    let preview = Runtime::new(config, DaemonOptions::default())
      .unwrap()
      .command_preview();

    assert!(preview.contains("adb-test -s phone.local:5555 push"));
    assert!(preview.contains(
      "scrcpy-test --serial phone.local:5555 --no-video --no-window --no-control --audio-buffer=250"
    ));
  }

  #[test]
  fn parses_active_display_geometry_from_window_displays() {
    let output = "\
WINDOW MANAGER DISPLAY CONTENTS
  Display: mDisplayId=1 (organized)
    init=1080x2520 420dpi  base=1080x2520 360dpi cur=2520x1080 app=2520x1080
  Display: mDisplayId=0 (organized)
    init=1968x2184 420dpi  base=1968x2184 360dpi cur=2184x1968 app=2184x1968
    overrideConfig={winConfig={ mRotation=ROTATION_270 }}
  DisplayRotation
    mRotation=3 mDeferredRotationPauseCount=0
";

    assert_eq!(
      parse_window_display_geometry(output),
      Some(VirtualAndroidBounds {
        width: 2184,
        height: 1968,
      })
    );
  }

  #[test]
  fn parses_portrait_display_geometry() {
    let output = "\
  Display: mDisplayId=0 (organized)
    init=1968x2184 420dpi base=1968x2184 360dpi cur=1968x2184 app=1968x2184
  DisplayRotation
    mRotation=0 mDeferredRotationPauseCount=0
";

    assert_eq!(
      parse_window_display_geometry(output),
      Some(VirtualAndroidBounds {
        width: 1968,
        height: 2184,
      })
    );
  }

  #[test]
  fn rejects_window_displays_without_an_active_cur_size() {
    let output = "\
  Display: mDisplayId=1 (organized)
    init=1080x2520 420dpi cur=2520x1080
";

    assert_eq!(parse_window_display_geometry(output), None);
  }

  #[test]
  fn dry_run_preview_enables_power_on_when_configured() {
    let config = Config {
      power_on_on_connect: true,
      ..Config::default()
    };

    let preview = Runtime::new(config, DaemonOptions::default())
      .unwrap()
      .command_preview();

    assert!(preview.contains("power_on=true"));
  }

  #[test]
  fn stay_awake_guard_restores_previous_android_setting() {
    let settings = FakeDeviceSettings::new("3");
    let calls = Rc::clone(&settings.calls);

    let mut guard = StayAwakeGuard::enable(Box::new(settings)).unwrap();
    guard.restore().unwrap();

    assert_eq!(
      calls.borrow().as_slice(),
      [
        SettingsCall::Get(STAY_AWAKE_SETTING.to_string()),
        SettingsCall::Put(
          STAY_AWAKE_SETTING.to_string(),
          STAY_AWAKE_WHILE_USB_CONNECTED.to_string(),
        ),
        SettingsCall::Put(STAY_AWAKE_SETTING.to_string(), "3".to_string()),
      ]
    );
  }

  #[test]
  fn stay_awake_guard_restores_only_once() {
    let settings = FakeDeviceSettings::new("0");
    let calls = Rc::clone(&settings.calls);

    let mut guard = StayAwakeGuard::enable(Box::new(settings)).unwrap();
    guard.restore().unwrap();
    guard.restore().unwrap();

    assert_eq!(
      calls.borrow().as_slice(),
      [
        SettingsCall::Get(STAY_AWAKE_SETTING.to_string()),
        SettingsCall::Put(
          STAY_AWAKE_SETTING.to_string(),
          STAY_AWAKE_WHILE_USB_CONNECTED.to_string(),
        ),
        SettingsCall::Put(STAY_AWAKE_SETTING.to_string(), "0".to_string()),
      ]
    );
  }

  #[test]
  fn stay_awake_guard_deletes_previously_absent_android_setting() {
    let settings = FakeDeviceSettings::absent();
    let calls = Rc::clone(&settings.calls);

    let mut guard = StayAwakeGuard::enable(Box::new(settings)).unwrap();
    guard.restore().unwrap();

    assert_eq!(
      calls.borrow().as_slice(),
      [
        SettingsCall::Get(STAY_AWAKE_SETTING.to_string()),
        SettingsCall::Put(
          STAY_AWAKE_SETTING.to_string(),
          STAY_AWAKE_WHILE_USB_CONNECTED.to_string(),
        ),
        SettingsCall::Delete(STAY_AWAKE_SETTING.to_string()),
      ]
    );
  }

  #[test]
  fn skips_audio_command_when_audio_is_disabled() {
    let mut config = Config::default();
    config.scrcpy.audio_enabled = false;

    assert!(audio_command_parts(&config).is_none());
  }

  #[test]
  fn swipe_activation_waits_until_outward_threshold() {
    let mut activation = SwipeActivation::new(Edge::Right, 24);

    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: 10.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Wait,
    );
    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: 13.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Wait,
    );
    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: 1.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Activate,
    );
  }

  #[test]
  fn swipe_activation_releases_when_user_moves_back_inward() {
    let mut activation = SwipeActivation::new(Edge::Right, 24);

    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: 8.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Wait,
    );
    assert_eq!(
      activation.update(PointerEvent::Motion {
        time: 0,
        dx: -24.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Release,
    );
  }

  #[test]
  fn swipe_activation_uses_edge_direction() {
    let mut left = SwipeActivation::new(Edge::Left, 4);
    let mut top = SwipeActivation::new(Edge::Top, 4);
    let mut bottom = SwipeActivation::new(Edge::Bottom, 4);

    assert_eq!(
      left.update(PointerEvent::Motion {
        time: 0,
        dx: -4.0,
        dy: 0.0,
      }),
      SwipeActivationDecision::Activate,
    );
    assert_eq!(
      top.update(PointerEvent::Motion {
        time: 0,
        dx: 0.0,
        dy: -4.0,
      }),
      SwipeActivationDecision::Activate,
    );
    assert_eq!(
      bottom.update(PointerEvent::Motion {
        time: 0,
        dx: 0.0,
        dy: 4.0,
      }),
      SwipeActivationDecision::Activate,
    );
  }

  #[test]
  fn enters_android_near_opposite_side_of_host_edge() {
    let bounds = VirtualAndroidBounds {
      width: 100,
      height: 200,
    };

    assert_eq!(entry_position(Edge::Right, bounds, 4), (3, 100));
    assert_eq!(entry_position(Edge::Left, bounds, 4), (96, 100));
    assert_eq!(entry_position(Edge::Bottom, bounds, 4), (50, 3));
    assert_eq!(entry_position(Edge::Top, bounds, 4), (50, 196));
  }

  #[test]
  fn homes_pointer_to_host_adjacent_edge() {
    let bounds = VirtualAndroidBounds {
      width: 100,
      height: 200,
    };

    let mut right = VirtualAndroidPointer::new(Edge::Right, bounds, 4);
    assert_eq!(right.home(), (-100, 0));
    assert_eq!(right.x, 0);

    let mut left = VirtualAndroidPointer::new(Edge::Left, bounds, 4);
    assert_eq!(left.home(), (100, 0));
    assert_eq!(left.x, 99);

    let mut bottom = VirtualAndroidPointer::new(Edge::Bottom, bounds, 4);
    assert_eq!(bottom.home(), (0, -200));
    assert_eq!(bottom.y, 0);

    let mut top = VirtualAndroidPointer::new(Edge::Top, bounds, 4);
    assert_eq!(top.home(), (0, 200));
    assert_eq!(top.y, 199);
  }

  #[test]
  fn trackpad_accumulates_fractional_movement_and_scroll_per_axis() {
    let mut pointer = VirtualAndroidPointer::new(
      Edge::Right,
      VirtualAndroidBounds {
        width: 100,
        height: 200,
      },
      4,
    );
    assert_eq!(pointer.motion(0.5, 0.0, 1.0), (0, 0));
    assert_eq!(pointer.motion(0.0, 1.0, 1.0), (0, 1));
    assert_eq!(pointer.motion(0.5, 0.0, 1.0), (1, 0));
    assert_eq!(pointer.motion(0.4, -0.2, 1.0), (0, 0));
    assert_eq!(pointer.motion(0.4, -0.4, 1.0), (1, -1));
    assert_eq!(pointer.scroll(0, 45.0), (0, 0));
    assert_eq!(pointer.scroll(1, -60.0), (0, 0));
    assert_eq!(pointer.scroll(0, 75.0), (0, -1));
    assert_eq!(pointer.scroll(1, -60.0), (-1, 0));
    assert_eq!(pointer.scroll(0, -240.0), (0, 2));
  }

  #[test]
  fn releases_from_android_right_edge_after_crossing_back_left() {
    let config = Config {
      android_edge: Edge::Right,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(20, 0));
    assert!(!pointer.update(-19, 0));
    assert!(pointer.update(-1, 0));
  }

  #[test]
  fn releases_from_android_left_edge_after_crossing_back_right() {
    let config = Config {
      android_edge: Edge::Left,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(-20, 0));
    assert!(!pointer.update(19, 0));
    assert!(pointer.update(1, 0));
  }

  #[test]
  fn releases_from_android_bottom_edge_after_crossing_back_up() {
    let config = Config {
      android_edge: Edge::Bottom,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(0, 20));
    assert!(!pointer.update(0, -19));
    assert!(pointer.update(0, -1));
  }

  #[test]
  fn releases_from_android_top_edge_after_crossing_back_down() {
    let config = Config {
      android_edge: Edge::Top,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(0, -20));
    assert!(!pointer.update(0, 19));
    assert!(pointer.update(0, 1));
  }

  #[test]
  fn does_not_release_before_pointer_enters_android_interior() {
    let config = Config {
      android_edge: Edge::Right,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    let mut pointer = VirtualAndroidPointer::new(
      config.android_edge,
      VirtualAndroidBounds {
        width: config.android_width.unwrap(),
        height: config.android_height.unwrap(),
      },
      config.release_pixels,
    );

    assert!(!pointer.update(-10, 0));
    assert!(!pointer.update(0, 0));
  }

  #[test]
  fn parses_adb_wm_physical_size() {
    assert_eq!(
      parse_wm_size("Physical size: 1440x3120\n"),
      Some(VirtualAndroidBounds {
        width: 1440,
        height: 3120,
      }),
    );
  }

  #[test]
  fn rejects_invalid_adb_wm_size() {
    assert_eq!(parse_wm_size("Physical size: 0x2400\n"), None);
  }

  #[cfg(any(target_os = "linux", target_os = "macos"))]
  #[test]
  fn aoa_defaults_to_usb_even_with_wireless_and_always_on_audio_configured() {
    let config = Config {
      usb_aoa: Some(crate::config::UsbAoaConfig {
        vendor_id: 0x04e8,
        serial: "phone".into(),
        width: 100,
        height: 200,
      }),
      network_address: Some("phone.local:5555".into()),
      ..Config::default()
    };
    let runtime = Runtime::new(config, DaemonOptions::default()).unwrap();
    assert!(!runtime.config.audio_always_on);
    let preview = runtime.command_preview();
    assert!(preview.contains("USB AOA"));
    assert!(!preview.contains("adb") && !preview.contains("scrcpy"));
  }

  #[test]
  fn selecting_a_missing_transport_never_uses_an_unpinned_device() {
    for mode in [Mode::Usb, Mode::Wired, Mode::Wireless] {
      let options = DaemonOptions {
        mode: Some(mode),
        ..Default::default()
      };
      assert!(Runtime::new(Config::default(), options).is_err());
    }
  }

  #[test]
  fn wired_and_wireless_pin_every_adb_consumer_to_the_chosen_link() {
    let config = Config {
      wired_serial: Some("phone123".into()),
      network_address: Some("phone.local:5555".into()),
      ..Config::default()
    };
    for (mode, target, other) in [
      (Mode::Wired, "phone123", "phone.local:5555"),
      (Mode::Wireless, "phone.local:5555", "phone123"),
    ] {
      let runtime = Runtime::new(
        config.clone(),
        DaemonOptions {
          mode: Some(mode),
          ..Default::default()
        },
      )
      .unwrap();
      let preview = runtime.command_preview();
      assert!(preview.contains(&format!("adb -s {target} push")));
      assert!(preview.contains(&format!("scrcpy --serial {target} --no-video")));
      assert!(!preview.contains(other));
      assert_eq!(
        runtime.config.network_address.is_some(),
        mode == Mode::Wireless
      );
      assert!(preview.contains("clipboard_autosync=true"));
    }
  }

  #[test]
  fn wired_rejects_network_targets_and_respects_disabled_sharing() {
    let options = || DaemonOptions {
      mode: Some(Mode::Wired),
      ..Default::default()
    };
    let mut config = Config {
      clipboard: false,
      ..Config::default()
    };
    for serial in [
      "phone.local:5555",
      "adb-x._adb-tls-connect._tcp",
      "emulator-5554",
    ] {
      config.wired_serial = Some(serial.into());
      assert!(Runtime::new(config.clone(), options()).is_err());
    }
    config.wired_serial = Some("physical".into());
    assert!(
      Runtime::new(config, options())
        .unwrap()
        .command_preview()
        .contains("clipboard_autosync=false")
    );
  }

  #[tokio::test(flavor = "current_thread")]
  async fn input_loss_during_homing_active_use_or_idle_releases_host_and_allows_reentry() {
    let runtime = Runtime::new(
      Config {
        audio_always_on: false,
        activation_pixels: 1,
        ..Config::default()
      },
      DaemonOptions::default(),
    )
    .unwrap();
    let releases = Rc::new(Cell::new(0));
    let stops = Rc::new(Cell::new(0));
    let motion = |dx| {
      CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
        time: 0,
        dx,
        dy: 0.0,
      }))
    };
    let mut capture = FakeCapture {
      events: [
        CaptureEvent::Begin,
        motion(10.0),
        CaptureEvent::Begin,
        motion(10.0),
        motion(2.0),
        CaptureEvent::Begin,
        motion(10.0),
        CaptureEvent::Begin,
        motion(10.0),
        motion(-20.0),
      ]
      .map(|event| Ok((ANDROID_CAPTURE_HANDLE, event)))
      .into(),
      releases: Rc::clone(&releases),
    };
    let mut faults = [
      InputFault::Move(1),
      InputFault::Move(3),
      InputFault::Unplug,
      InputFault::None,
    ]
    .into_iter();
    runtime
      .run_capture_loop(&mut capture, || {
        std::future::ready(Ok(FakeSession {
          pointer: VirtualAndroidPointer::new(
            Edge::Right,
            VirtualAndroidBounds {
              width: 100,
              height: 200,
            },
            4,
          ),
          stops: Rc::clone(&stops),
          moves: Rc::new(RefCell::new(Vec::new())),
          fault: faults.next().unwrap(),
          fail_stop: false,
        }))
      })
      .await
      .unwrap();
    assert_eq!(releases.get(), 4);
    assert_eq!(stops.get(), 3); // The first session never finished homing.
  }

  #[tokio::test(flavor = "current_thread")]
  async fn offline_phone_releases_capture_and_allows_another_swipe() {
    let runtime = Runtime::new(
      Config {
        audio_always_on: false,
        ..Config::default()
      },
      DaemonOptions::default(),
    )
    .unwrap();
    let releases = Rc::new(Cell::new(0));
    let swipe = CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
      time: 0,
      dx: 30.0,
      dy: 0.0,
    }));
    let mut capture = FakeCapture {
      events: [CaptureEvent::Begin, swipe, CaptureEvent::Begin, swipe]
        .map(|event| Ok((ANDROID_CAPTURE_HANDLE, event)))
        .into(),
      releases: Rc::clone(&releases),
    };
    runtime
      .run_capture_loop(&mut capture, || {
        std::future::ready(Err::<FakeSession, _>(anyhow::anyhow!("phone offline")))
      })
      .await
      .unwrap();
    assert_eq!(releases.get(), 2);
  }

  #[tokio::test(flavor = "current_thread")]
  async fn runtime_releases_capture_when_android_focus_returns_to_host() {
    let mut config = Config {
      activation_pixels: 1,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    config.scrcpy.audio_enabled = false;
    let session_config = config.clone();
    let runtime = Runtime::new(config, DaemonOptions::default()).unwrap();
    let releases = Rc::new(Cell::new(0));
    let starts = Rc::new(Cell::new(0));
    let stops = Rc::new(Cell::new(0));
    let moves = Rc::new(RefCell::new(Vec::new()));
    let mut capture = FakeCapture {
      events: VecDeque::from([
        Ok((ANDROID_CAPTURE_HANDLE, CaptureEvent::Begin)),
        Ok((
          ANDROID_CAPTURE_HANDLE,
          CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: 10.0,
            dy: 0.0,
          })),
        )),
        Ok((
          ANDROID_CAPTURE_HANDLE,
          CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: -10.0,
            dy: 0.0,
          })),
        )),
      ]),
      releases: Rc::clone(&releases),
    };

    runtime
      .run_capture_loop(&mut capture, || {
        starts.set(starts.get() + 1);
        std::future::ready(Ok(FakeSession {
          pointer: VirtualAndroidPointer::new(
            session_config.android_edge,
            VirtualAndroidBounds {
              width: session_config.android_width.unwrap(),
              height: session_config.android_height.unwrap(),
            },
            session_config.release_pixels,
          ),
          stops: Rc::clone(&stops),
          moves: Rc::clone(&moves),
          fault: InputFault::None,
          fail_stop: false,
        }))
      })
      .await
      .unwrap();

    assert_eq!(starts.get(), 1);
    assert_eq!(stops.get(), 1);
    assert_eq!(releases.get(), 1);
    // The first forwarded move homes the cursor to the host-adjacent (left)
    // edge; the second is the triggering motion continuing from there.
    assert_eq!(*moves.borrow(), vec![(-100, 0), (10, 0)]);
  }

  #[tokio::test(flavor = "current_thread")]
  async fn runtime_releases_capture_when_android_focus_cleanup_fails() {
    let mut config = Config {
      activation_pixels: 1,
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 4,
      ..Config::default()
    };
    config.scrcpy.audio_enabled = false;
    let session_config = config.clone();
    let runtime = Runtime::new(config, DaemonOptions::default()).unwrap();
    let releases = Rc::new(Cell::new(0));
    let starts = Rc::new(Cell::new(0));
    let stops = Rc::new(Cell::new(0));
    let moves = Rc::new(RefCell::new(Vec::new()));
    let mut capture = FakeCapture {
      events: VecDeque::from([
        Ok((ANDROID_CAPTURE_HANDLE, CaptureEvent::Begin)),
        Ok((
          ANDROID_CAPTURE_HANDLE,
          CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: 10.0,
            dy: 0.0,
          })),
        )),
        Ok((
          ANDROID_CAPTURE_HANDLE,
          CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
            time: 0,
            dx: -10.0,
            dy: 0.0,
          })),
        )),
      ]),
      releases: Rc::clone(&releases),
    };

    let error = runtime
      .run_capture_loop(&mut capture, || {
        starts.set(starts.get() + 1);
        std::future::ready(Ok(FakeSession {
          pointer: VirtualAndroidPointer::new(
            session_config.android_edge,
            VirtualAndroidBounds {
              width: session_config.android_width.unwrap(),
              height: session_config.android_height.unwrap(),
            },
            session_config.release_pixels,
          ),
          stops: Rc::clone(&stops),
          moves: Rc::clone(&moves),
          fault: InputFault::None,
          fail_stop: true,
        }))
      })
      .await
      .unwrap_err();

    assert_eq!(starts.get(), 1);
    assert_eq!(stops.get(), 1);
    assert_eq!(releases.get(), 1);
    assert!(error.to_string().contains("focus cleanup failed"));
  }

  struct FakeCapture {
    events: VecDeque<io::Result<(u64, CaptureEvent)>>,
    releases: Rc<Cell<usize>>,
  }

  impl futures_util::Stream for FakeCapture {
    type Item = io::Result<(u64, CaptureEvent)>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
      Poll::Ready(self.get_mut().events.pop_front())
    }
  }

  impl CaptureRuntime<io::Error> for FakeCapture {
    fn release_requested(&self) -> bool {
      false
    }

    async fn release_capture(&mut self) -> Result<()> {
      self.releases.set(self.releases.get() + 1);
      Ok(())
    }
  }

  #[derive(Debug, Eq, PartialEq)]
  enum SettingsCall {
    Get(String),
    Put(String, String),
    Delete(String),
  }

  struct FakeDeviceSettings {
    previous_value: Option<String>,
    calls: Rc<RefCell<Vec<SettingsCall>>>,
  }

  impl FakeDeviceSettings {
    fn new(previous_value: &str) -> Self {
      Self {
        previous_value: Some(previous_value.to_string()),
        calls: Rc::new(RefCell::new(Vec::new())),
      }
    }

    fn absent() -> Self {
      Self {
        previous_value: None,
        calls: Rc::new(RefCell::new(Vec::new())),
      }
    }
  }

  impl DeviceSettings for FakeDeviceSettings {
    fn get_global_setting(&self, name: &str) -> Result<Option<String>> {
      self
        .calls
        .borrow_mut()
        .push(SettingsCall::Get(name.to_string()));
      Ok(self.previous_value.clone())
    }

    fn put_global_setting(&self, name: &str, value: &str) -> Result<()> {
      self
        .calls
        .borrow_mut()
        .push(SettingsCall::Put(name.to_string(), value.to_string()));
      Ok(())
    }

    fn delete_global_setting(&self, name: &str) -> Result<()> {
      self
        .calls
        .borrow_mut()
        .push(SettingsCall::Delete(name.to_string()));
      Ok(())
    }
  }

  enum InputFault {
    None,
    Move(usize),
    Unplug,
  }

  struct FakeSession {
    pointer: VirtualAndroidPointer,
    stops: Rc<Cell<usize>>,
    moves: Rc<RefCell<Vec<(i32, i32)>>>,
    fault: InputFault,
    fail_stop: bool,
  }

  impl FocusSession for FakeSession {
    fn transport(&self) -> &'static str {
      "adb"
    }

    fn pointer_mut(&mut self) -> &mut VirtualAndroidPointer {
      &mut self.pointer
    }

    fn move_mouse(&mut self, dx: i32, dy: i32) -> Result<()> {
      let mut moves = self.moves.borrow_mut();
      moves.push((dx, dy));
      if matches!(self.fault, InputFault::Move(n) if n == moves.len()) {
        bail!("USB transfer failed");
      }
      Ok(())
    }

    async fn disconnected(&mut self) {
      if !matches!(self.fault, InputFault::Unplug) {
        std::future::pending().await
      }
    }

    fn set_mouse_button(&mut self, _button: MouseButton, _pressed: bool) -> Result<()> {
      Ok(())
    }

    fn scroll_mouse(&mut self, _hscroll: i32, _vscroll: i32) -> Result<()> {
      Ok(())
    }

    async fn set_key(&mut self, _linux_key: u32, _pressed: bool) -> Result<()> {
      Ok(())
    }

    fn stop(self) -> Result<()> {
      self.stops.set(self.stops.get() + 1);
      if self.fail_stop {
        bail!("focus cleanup failed");
      }
      Ok(())
    }
  }
}
