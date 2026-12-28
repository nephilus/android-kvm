use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, warn};

use crate::clipboard;

use crate::hid::{
  HID_ID_KEYBOARD, HID_ID_MOUSE, HidTransport, KEYBOARD_REPORT_DESC, MOUSE_REPORT_DESC,
};
use crate::scrcpy::shell_words;

const TYPE_UHID_CREATE: u8 = 12;
const TYPE_UHID_INPUT: u8 = 13;
const TYPE_UHID_DESTROY: u8 = 14;
const SERVER_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_ACCEPT_POLL: Duration = Duration::from_millis(25);

struct ScrcpyControl<W> {
  writer: W,
}

pub struct ScrcpyServerControl {
  process: Child,
  control: ScrcpyControl<TcpStream>,
  clipboard: bool,
  reader: tokio::task::JoinHandle<()>,
  adb: String,
  serial: Option<String>,
  socket_name: String,
  stopped: bool,
}

pub struct ScrcpyServerOptions<'a> {
  pub adb: &'a str,
  pub serial: Option<&'a str>,
  pub scrcpy_binary: &'a str,
  pub server_path: Option<&'a str>,
  pub port: u16,
  pub power_on: bool,
  pub clipboard: bool,
}

impl ScrcpyServerControl {
  pub fn command_preview(options: ScrcpyServerOptions<'_>) -> String {
    let device_server_path = "/data/local/tmp/scrcpy-server.jar";
    let host_server_path = options.server_path.unwrap_or("<scrcpy-server-from-scrcpy>");
    let control_port = if options.port == 0 {
      "<allocated-control-port>".to_string()
    } else {
      options.port.to_string()
    };
    let socket_name = "scrcpy_<random-scid>";
    let power_on = scrcpy_bool_option("power_on", options.power_on);
    let autosync = scrcpy_bool_option("clipboard_autosync", options.clipboard);

    [
      shell_words(adb_words(options.adb, options.serial).chain([
        "push",
        "--sync",
        host_server_path,
        device_server_path,
      ])),
      shell_words(adb_words(options.adb, options.serial).chain([
        "reverse",
        &format!("localabstract:{socket_name}"),
        &format!("tcp:{control_port}"),
      ])),
      shell_words(adb_words(options.adb, options.serial).chain([
        "shell",
        &format!("CLASSPATH={device_server_path}"),
        "app_process",
        "/",
        "com.genymobile.scrcpy.Server",
        "<scrcpy-version>",
        "scid=<random-scid>",
        "log_level=info",
        "video=false",
        "audio=false",
        "control=true",
        "send_dummy_byte=false",
        "send_device_meta=false",
        "send_frame_meta=false",
        &autosync,
        "cleanup=false",
        &power_on,
      ])),
      format!(
        "# scrcpy binary used for server discovery: {}",
        options.scrcpy_binary
      ),
    ]
    .join("\n")
  }

  pub fn start(options: ScrcpyServerOptions<'_>) -> Result<Self> {
    let server_path = resolve_server_path(options.scrcpy_binary, options.server_path)?;
    let version = scrcpy_version(options.scrcpy_binary)?;
    let scid = random_scid()?;
    let socket_name = format!("scrcpy_{scid:08x}");
    let device_server_path = "/data/local/tmp/scrcpy-server.jar";
    let power_on = scrcpy_bool_option("power_on", options.power_on);
    let mut share = options.clipboard;
    if share
      && (std::env::var_os("WAYLAND_DISPLAY").is_none()
        || which("wl-copy").is_err()
        || which("wl-paste").is_err())
    {
      warn!("clipboard sharing needs Wayland and wl-clipboard");
      share = false;
    }
    let autosync = scrcpy_bool_option("clipboard_autosync", share);

    ensure_success(
      adb_command(options.adb, options.serial)
        .args([
          "push",
          "--sync",
          server_path
            .to_str()
            .context("non-utf8 scrcpy server path")?,
          device_server_path,
        ])
        .status()
        .with_context(|| format!("failed to push scrcpy server with {}", options.adb))?,
      "adb push scrcpy-server",
    )?;

    let listener = TcpListener::bind(("127.0.0.1", options.port))
      .with_context(|| format!("failed to listen on 127.0.0.1:{}", options.port))?;
    let control_port = listener
      .local_addr()
      .context("failed to read control listener address")?
      .port();
    listener
      .set_nonblocking(true)
      .context("failed to configure control listener")?;

    ensure_success(
      adb_command(options.adb, options.serial)
        .args([
          "reverse",
          &format!("localabstract:{socket_name}"),
          &format!("tcp:{control_port}"),
        ])
        .status()
        .with_context(|| format!("failed to create adb reverse tunnel with {}", options.adb))?,
      "adb reverse scrcpy control socket",
    )?;

    let mut process = adb_command(options.adb, options.serial)
      .args([
        "shell",
        &format!("CLASSPATH={device_server_path}"),
        "app_process",
        "/",
        "com.genymobile.scrcpy.Server",
        &version,
        &format!("scid={scid:08x}"),
        "log_level=info",
        "video=false",
        "audio=false",
        "control=true",
        "send_dummy_byte=false",
        "send_device_meta=false",
        "send_frame_meta=false",
        &autosync,
        "cleanup=false",
        &power_on,
      ])
      .stdin(Stdio::null())
      .stderr(Stdio::piped())
      .spawn()
      .with_context(|| format!("failed to start scrcpy server with {}", options.adb))?;

    let stream = accept_control_connection(&listener, &mut process)
      .context("failed to accept scrcpy control connection")?;
    stream
      .set_nodelay(true)
      .context("failed to set TCP_NODELAY on control socket")?;
    stream
      .set_write_timeout(Some(Duration::from_secs(2)))
      .context("failed to configure control socket timeout")?;

    // Devices live for this focus cycle. Android exposes the pointer while
    // the UHID mouse exists; both devices are destroyed before the server
    // stops so the soft keyboard is usable again on the host.
    let mut control = ScrcpyControl::new(stream);
    let reader = match control
      .create_mouse()
      .and_then(|_| control.create_keyboard())
      .and_then(|()| control.writer.try_clone())
      .context("failed to create UHID input devices")
    {
      Ok(stream) => clipboard::listen(stream, share),
      Err(error) => {
        if let Err(kill_error) = process.kill() {
          debug!(error = %kill_error, "failed to kill scrcpy server after UHID setup failure");
        }
        let _ = process.wait();
        let _ = adb_command(options.adb, options.serial)
          .args([
            "reverse",
            "--remove",
            &format!("localabstract:{socket_name}"),
          ])
          .status();
        return Err(error);
      }
    };

    Ok(Self {
      process,
      control,
      clipboard: share,
      reader,
      adb: options.adb.to_string(),
      serial: options.serial.map(str::to_string),
      socket_name,
      stopped: false,
    })
  }

  pub fn send_report(&mut self, id: u16, data: &[u8]) -> Result<()> {
    self.control.send_report(id, data)
  }

  pub async fn before_paste(&mut self) -> Result<bool> {
    if !self.clipboard {
      return Ok(true);
    }
    clipboard::before_paste(&mut self.control.writer).await
  }

  pub async fn disconnected(&mut self) {
    let _ = (&mut self.reader).await;
  }

  pub fn stop(&mut self) -> Result<()> {
    if self.stopped {
      return Ok(());
    }
    self.stopped = true;
    if let Err(e) = self.control.destroy_keyboard() {
      debug!(error = %e, "failed to send UHID keyboard destroy during stop");
    }
    if let Err(e) = self.control.destroy_mouse() {
      debug!(error = %e, "failed to send UHID mouse destroy during stop");
    }
    self.reader.abort();
    let _ = self.control.writer.shutdown(Shutdown::Both);
    if let Err(e) = self.process.kill() {
      debug!(error = %e, "failed to kill scrcpy server process");
    }
    if let Err(e) = self.process.wait() {
      debug!(error = %e, "failed to wait for scrcpy server process");
    }
    if let Err(e) = adb_command(&self.adb, self.serial.as_deref())
      .args([
        "reverse",
        "--remove",
        &format!("localabstract:{}", self.socket_name),
      ])
      .status()
    {
      debug!(error = %e, "failed to remove adb reverse rule during stop");
    }
    Ok(())
  }
}

impl Drop for ScrcpyServerControl {
  fn drop(&mut self) {
    let _ = self.stop();
  }
}

impl<W: Write> ScrcpyControl<W> {
  fn new(writer: W) -> Self {
    Self { writer }
  }

  pub fn create_keyboard(&mut self) -> io::Result<()> {
    self.create_hid(HID_ID_KEYBOARD, KEYBOARD_REPORT_DESC)
  }

  pub fn create_mouse(&mut self) -> io::Result<()> {
    self.create_hid(HID_ID_MOUSE, MOUSE_REPORT_DESC)
  }

  fn create_hid(&mut self, id: u16, report_desc: &[u8]) -> io::Result<()> {
    let mut msg = Vec::with_capacity(1 + 2 + 2 + 2 + 1 + 2 + report_desc.len());
    msg.push(TYPE_UHID_CREATE);
    write_u16(&mut msg, id);
    write_u16(&mut msg, 0);
    write_u16(&mut msg, 0);
    msg.push(0);
    write_u16(&mut msg, report_desc.len() as u16);
    msg.extend_from_slice(report_desc);
    self.writer.write_all(&msg)
  }

  pub fn destroy_mouse(&mut self) -> io::Result<()> {
    self.destroy_hid(HID_ID_MOUSE)
  }

  pub fn destroy_keyboard(&mut self) -> io::Result<()> {
    self.destroy_hid(HID_ID_KEYBOARD)
  }

  fn destroy_hid(&mut self, id: u16) -> io::Result<()> {
    let mut msg = Vec::with_capacity(3);
    msg.push(TYPE_UHID_DESTROY);
    write_u16(&mut msg, id);
    self.writer.write_all(&msg)
  }
}

impl<W: Write> HidTransport for ScrcpyControl<W> {
  fn send_report(&mut self, id: u16, data: &[u8]) -> Result<()> {
    // Five-byte scrcpy header plus a mouse (5) or boot keyboard (8) report.
    let mut msg = [0; 5 + 8];
    msg[0] = TYPE_UHID_INPUT;
    msg[1..3].copy_from_slice(&id.to_be_bytes());
    msg[3..5].copy_from_slice(&(data.len() as u16).to_be_bytes());
    msg[5..5 + data.len()].copy_from_slice(data);
    self
      .writer
      .write_all(&msg[..5 + data.len()])
      .context("failed to send UHID input")
  }
}

fn write_u16(buf: &mut Vec<u8>, value: u16) {
  buf.extend_from_slice(&value.to_be_bytes());
}

pub(crate) fn adb_command(adb: &str, serial: Option<&str>) -> Command {
  let mut command = Command::new(adb);
  if let Some(serial) = serial {
    command.args(["-s", serial]);
  }
  command
}

/// Connects adb to a device already reachable over the network (having been
/// paired/enabled by the user beforehand). `adb connect` exits 0 even when it
/// fails, so success is also verified through the device state.
pub(crate) async fn adb_connect(adb: &str, address: &str) -> Result<()> {
  let connected = || async {
    let state = tokio::process::Command::from(adb_command(adb, Some(address)))
      .arg("get-state")
      .kill_on_drop(true)
      .output()
      .await
      .with_context(|| format!("failed to check state of {address}"))?;
    Ok::<_, anyhow::Error>(state.status.success() && state.stdout.trim_ascii() == b"device")
  };
  if connected().await? {
    return Ok(());
  }

  let output = tokio::process::Command::new(adb)
    .args(["connect", address])
    .kill_on_drop(true)
    .output()
    .await
    .with_context(|| format!("failed to execute {adb} connect {address}"))?;
  if !connected().await? {
    bail!(
      "wireless ADB device {address} unavailable: {} {}",
      String::from_utf8_lossy(&output.stdout).trim(),
      String::from_utf8_lossy(&output.stderr).trim(),
    );
  }
  Ok(())
}

fn scrcpy_bool_option(name: &str, enabled: bool) -> String {
  format!("{name}={enabled}")
}

fn adb_words<'a>(adb: &'a str, serial: Option<&'a str>) -> impl Iterator<Item = &'a str> {
  std::iter::once(adb).chain(serial.into_iter().flat_map(|serial| ["-s", serial]))
}

fn accept_control_connection(listener: &TcpListener, process: &mut Child) -> Result<TcpStream> {
  let deadline = Instant::now() + SERVER_CONNECT_TIMEOUT;

  loop {
    match listener.accept() {
      Ok((stream, _)) => return Ok(stream),
      Err(error) if error.kind() == ErrorKind::WouldBlock => {}
      Err(error) => return Err(error).context("control listener accept failed"),
    }

    if let Some(status) = process
      .try_wait()
      .context("failed to inspect scrcpy server process")?
    {
      let stderr = read_server_stderr(process);
      bail!("scrcpy server exited before opening control socket: {status}{stderr}");
    }

    if Instant::now() >= deadline {
      process.kill().ok();
      let status = process.wait().ok();
      let stderr = read_server_stderr(process);
      bail!(
        "timed out after {}s waiting for scrcpy control socket; server status: {}{stderr}",
        SERVER_CONNECT_TIMEOUT.as_secs(),
        format_server_status(status),
      );
    }

    std::thread::sleep(SERVER_ACCEPT_POLL);
  }
}

fn read_server_stderr(process: &mut Child) -> String {
  let Some(mut stderr) = process.stderr.take() else {
    return String::new();
  };
  let mut output = String::new();
  match stderr.read_to_string(&mut output) {
    Ok(_) if output.trim().is_empty() => String::new(),
    Ok(_) => format!("; stderr: {}", output.trim()),
    Err(error) => format!("; failed to read stderr: {error}"),
  }
}

fn format_server_status(status: Option<ExitStatus>) -> String {
  status.map_or_else(
    || "killed after timeout".to_string(),
    |status| status.to_string(),
  )
}

fn random_scid() -> Result<u32> {
  let mut bytes = [0u8; 4];
  getrandom::fill(&mut bytes)
    .map_err(|error| anyhow::anyhow!("failed to generate scrcpy scid: {error}"))?;
  // Mask to the signed-int range so the value parses on scrcpy 4.0, which uses
  // Integer.parseInt (signed 32-bit) for the `scid` option. Any value with bit 31
  // set (>= 0x80000000) overflows and triggers NumberFormatException on the server.
  // Scrcpy 4.1+ switched to Long.parseLong, so this mask is harmless there too.
  let scid = u32::from_ne_bytes(bytes) & 0x7FFF_FFFF;
  Ok(scid.max(1))
}

pub(crate) fn ensure_success(status: std::process::ExitStatus, label: &str) -> Result<()> {
  if status.success() {
    return Ok(());
  }

  bail!("{label} exited with {status}")
}

fn resolve_server_path(scrcpy_binary: &str, configured: Option<&str>) -> Result<PathBuf> {
  if let Some(path) = configured {
    return Ok(PathBuf::from(path));
  }

  if let Ok(path) = std::env::var("SCRCPY_SERVER_PATH") {
    return Ok(PathBuf::from(path));
  }

  let binary = which(scrcpy_binary)?;
  let Some(prefix) = binary.parent().and_then(|bin| bin.parent()) else {
    bail!("failed to infer scrcpy prefix from {}", binary.display());
  };

  Ok(prefix.join("share/scrcpy/scrcpy-server"))
}

fn scrcpy_version(scrcpy_binary: &str) -> Result<String> {
  let output = Command::new(scrcpy_binary)
    .arg("--version")
    .output()
    .with_context(|| format!("failed to execute {scrcpy_binary} --version"))?;
  if !output.status.success() {
    bail!("{scrcpy_binary} --version exited with {}", output.status);
  }
  let stdout = String::from_utf8_lossy(&output.stdout);
  let first = stdout
    .lines()
    .next()
    .context("scrcpy --version printed no output")?;
  first
    .split_whitespace()
    .nth(1)
    .map(str::to_string)
    .context("failed to parse scrcpy version")
}

fn which(binary: &str) -> Result<PathBuf> {
  if binary.contains('/') {
    return Ok(PathBuf::from(binary));
  }
  let path = std::env::var_os("PATH").context("PATH is not set")?;
  for dir in std::env::split_paths(&path) {
    let candidate = dir.join(binary);
    if candidate.is_file() {
      return Ok(candidate);
    }
  }
  bail!("failed to find {binary} in PATH")
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::hid::{HidControl, MouseButton};

  fn input(out: &mut Vec<u8>) -> HidControl<ScrcpyControl<&mut Vec<u8>>> {
    HidControl::new(ScrcpyControl::new(out))
  }

  #[test]
  fn serializes_mouse_create_message() {
    let mut out = Vec::new();
    ScrcpyControl::new(&mut out).create_mouse().unwrap();

    assert_eq!(out[0], TYPE_UHID_CREATE);
    assert_eq!(&out[1..3], &HID_ID_MOUSE.to_be_bytes());
    assert_eq!(&out[8..10], &(MOUSE_REPORT_DESC.len() as u16).to_be_bytes());
    assert_eq!(&out[10..], MOUSE_REPORT_DESC);
  }

  #[test]
  fn serializes_mouse_motion_input_message() {
    let mut out = Vec::new();
    input(&mut out).move_mouse(5, -4).unwrap();

    assert_eq!(
      out,
      vec![
        TYPE_UHID_INPUT,
        0,
        HID_ID_MOUSE as u8,
        0,
        5,
        0,
        5,
        252,
        0,
        0
      ]
    );
  }

  #[test]
  fn serializes_mouse_button_message() {
    let mut out = Vec::new();
    input(&mut out)
      .set_mouse_button(MouseButton::Left, true)
      .unwrap();

    assert_eq!(
      out,
      vec![TYPE_UHID_INPUT, 0, HID_ID_MOUSE as u8, 0, 5, 1, 0, 0, 0, 0]
    );
  }

  #[test]
  fn serializes_keyboard_create_message() {
    let mut out = Vec::new();
    ScrcpyControl::new(&mut out).create_keyboard().unwrap();

    assert_eq!(out[0], TYPE_UHID_CREATE);
    assert_eq!(&out[1..3], &HID_ID_KEYBOARD.to_be_bytes());
    assert_eq!(
      &out[8..10],
      &(KEYBOARD_REPORT_DESC.len() as u16).to_be_bytes()
    );
    assert_eq!(&out[10..], KEYBOARD_REPORT_DESC);
  }

  #[test]
  fn serializes_keyboard_key_message() {
    let mut out = Vec::new();
    input(&mut out).set_key(30, true).unwrap();

    assert_eq!(
      out,
      vec![
        TYPE_UHID_INPUT,
        0,
        HID_ID_KEYBOARD as u8,
        0,
        8,
        0,
        0,
        4,
        0,
        0,
        0,
        0,
        0
      ]
    );
  }

  #[test]
  fn maps_evdev_number_and_symbol_keys_to_usb_hid_usages() {
    let mut out = Vec::new();
    let mut control = input(&mut out);

    control.set_key(2, true).unwrap();
    control.set_key(2, false).unwrap();
    control.set_key(12, true).unwrap();

    assert_eq!(keyboard_report_at(&out, 0), [0, 0, 0x1e, 0, 0, 0, 0, 0]);
    assert_eq!(keyboard_report_at(&out, 1), [0; 8]);
    assert_eq!(keyboard_report_at(&out, 2), [0, 0, 0x2d, 0, 0, 0, 0, 0]);
  }

  #[test]
  fn maps_evdev_modifiers_to_usb_hid_modifier_byte() {
    let mut out = Vec::new();
    let mut control = input(&mut out);

    control.set_key(42, true).unwrap();
    control.set_key(30, true).unwrap();

    assert_eq!(keyboard_report_at(&out, 0), [0x02, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(keyboard_report_at(&out, 1), [0x02, 0, 0x04, 0, 0, 0, 0, 0]);
  }

  #[test]
  fn paste_accepts_either_control_but_not_other_shortcuts_or_held_keys() {
    for ctrl in [29, 97] {
      let mut out = Vec::new();
      let mut control = input(&mut out);
      assert!(!control.ctrl_only());
      control.set_key(ctrl, true).unwrap();
      assert!(control.ctrl_only());
      for key in [42, 56, 47] {
        control.set_key(key, true).unwrap();
        assert!(!control.ctrl_only());
        control.set_key(key, false).unwrap();
        assert!(control.ctrl_only());
      }
      control.set_key(ctrl, false).unwrap();
      assert!(!control.ctrl_only());
    }
  }

  #[test]
  fn maps_esc_to_usb_hid_instead_of_release_shortcut() {
    let mut out = Vec::new();
    input(&mut out).set_key(1, true).unwrap();

    assert_eq!(keyboard_report_at(&out, 0), [0, 0, 0x29, 0, 0, 0, 0, 0]);
  }

  #[test]
  fn server_command_preview_uses_direct_app_process_control_path() {
    let preview = ScrcpyServerControl::command_preview(ScrcpyServerOptions {
      adb: "adb-test",
      serial: Some("device-1"),
      scrcpy_binary: "scrcpy-test",
      server_path: Some("/tmp/scrcpy-server"),
      port: 27183,
      power_on: false,
      clipboard: false,
    });

    assert!(preview.contains("adb-test -s device-1 push --sync /tmp/scrcpy-server"));
    assert!(
      preview
        .contains("adb-test -s device-1 reverse 'localabstract:scrcpy_<random-scid>' tcp:27183")
    );
    assert!(preview.contains("adb-test -s device-1 shell CLASSPATH=/data/local/tmp/scrcpy-server.jar app_process / com.genymobile.scrcpy.Server"));
    assert!(preview.contains("power_on=false"));
    assert!(preview.contains("# scrcpy binary used for server discovery: scrcpy-test"));
    assert!(!preview.contains("scrcpy --no-video"));
  }

  #[test]
  fn server_command_preview_can_power_on_device() {
    let preview = ScrcpyServerControl::command_preview(ScrcpyServerOptions {
      adb: "adb-test",
      serial: None,
      scrcpy_binary: "scrcpy-test",
      server_path: None,
      port: 0,
      power_on: true,
      clipboard: true,
    });

    assert!(preview.contains("power_on=true"));
  }

  #[cfg(unix)]
  #[test]
  fn accept_control_connection_reports_server_exit_stderr() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut process = Command::new("sh")
      .args(["-c", "printf server-failed >&2; exit 7"])
      .stderr(Stdio::piped())
      .spawn()
      .unwrap();

    let error = accept_control_connection(&listener, &mut process).unwrap_err();
    let message = error.to_string();

    assert!(message.contains("scrcpy server exited before opening control socket"));
    assert!(message.contains("server-failed"));
  }

  fn keyboard_report_at(out: &[u8], index: usize) -> [u8; 8] {
    let start = index * 13;
    assert_eq!(out[start], TYPE_UHID_INPUT);
    assert_eq!(&out[start + 1..start + 3], &HID_ID_KEYBOARD.to_be_bytes());
    assert_eq!(&out[start + 3..start + 5], &(8u16).to_be_bytes());
    out[start + 5..start + 13].try_into().unwrap()
  }
}
