use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::debug;

use crate::edge::Edge;
use crate::scrcpy::ScrcpyConfig;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct UsbAoaConfig {
  pub vendor_id: u16,
  pub serial: String,
  // AOA is input-only; display geometry cannot be queried over this transport.
  pub width: i32,
  pub height: i32,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct Config {
  pub android_edge: Edge,
  pub activation_pixels: u32,
  pub release_pixels: u32,
  pub poll_interval_ms: u64,
  pub pointer_scale: f32,
  pub android_pointer_gain: f32,
  pub audio_always_on: bool,
  pub keep_awake_while_connected: bool,
  pub power_on_on_connect: bool,
  pub adb_binary: String,
  pub network_address: Option<String>,
  pub wired_serial: Option<String>,
  pub usb_aoa: Option<UsbAoaConfig>,
  pub clipboard: bool,
  pub android_width: Option<i32>,
  pub android_height: Option<i32>,
  pub scrcpy_server_path: Option<String>,
  pub control_port: u16,
  pub scrcpy: ScrcpyConfig,
}

impl Default for Config {
  fn default() -> Self {
    Self {
      android_edge: Edge::Right,
      activation_pixels: 24,
      release_pixels: 4,
      poll_interval_ms: 16,
      pointer_scale: 1.0,
      android_pointer_gain: 1.0,
      audio_always_on: true,
      keep_awake_while_connected: true,
      power_on_on_connect: false,
      adb_binary: "adb".to_string(),
      network_address: None,
      wired_serial: None,
      usb_aoa: None,
      clipboard: true,
      android_width: None,
      android_height: None,
      scrcpy_server_path: None,
      control_port: 0,
      scrcpy: ScrcpyConfig::default(),
    }
  }
}

// Named phones share the desktop preferences, never another phone's endpoints.
#[derive(Deserialize)]
struct Setup {
  device: Option<String>,
  #[serde(default)]
  devices: BTreeMap<String, Device>,
  #[serde(flatten)]
  config: Config,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Device {
  serial: String,
  network_address: Option<String>,
  vendor_id: Option<u16>,
  width: Option<i32>,
  height: Option<i32>,
}

impl Setup {
  fn resolve(mut self) -> Result<Config> {
    let mut config = self.config;
    if self.devices.is_empty() && self.device.is_none() {
      return Ok(config);
    }
    if config.usb_aoa.is_some()
      || config.wired_serial.is_some()
      || config.network_address.is_some()
      || config.scrcpy.serial.is_some()
    {
      bail!("put all phone targets in [devices.NAME] when using named devices");
    }
    if self.devices.keys().any(|name| {
      name.is_empty()
        || name.len() > 18
        || !name
          .bytes()
          .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    }) {
      bail!("use 1–18 ASCII letters, digits, hyphens or underscores for each device name");
    }
    let name = self
      .device
      .context("set device to a configured phone name")?;
    let phone = self.devices.remove(&name).context("unknown device")?;
    config.network_address = phone.network_address;
    match (phone.vendor_id, phone.width, phone.height) {
      (Some(vendor_id), Some(width), Some(height)) => {
        config.usb_aoa = Some(UsbAoaConfig {
          vendor_id,
          width,
          height,
          serial: phone.serial,
        });
      }
      (None, None, None) => config.wired_serial = Some(phone.serial),
      _ => bail!("configure vendor-id, width and height together for USB AOA"),
    }
    Ok(config)
  }
}

impl Config {
  pub fn load(path: Option<&Path>) -> Result<Self> {
    let Some(path) = path.map(PathBuf::from).or_else(default_config_path) else {
      debug!("no config path found, using defaults");
      return Ok(Self::default());
    };

    if !path.exists() {
      debug!(path = %path.display(), "config file not found, using defaults");
      return Ok(Self::default());
    }

    let raw = fs::read_to_string(&path)
      .with_context(|| format!("failed to read config at {}", path.display()))?;
    toml::from_str::<Setup>(&raw)
      .with_context(|| format!("failed to parse config at {}", path.display()))?
      .resolve()
  }

  pub fn phone_serial(&self) -> Option<&str> {
    self
      .usb_aoa
      .as_ref()
      .map(|usb| usb.serial.as_str())
      .or(self.wired_serial.as_deref())
  }

  pub fn validate(&self) -> Result<()> {
    if self.activation_pixels == 0 {
      bail!("activation-pixels must be greater than 0");
    }
    if self.release_pixels == 0 {
      bail!("release-pixels must be greater than 0");
    }
    if !self.pointer_scale.is_finite() || self.pointer_scale <= 0.0 {
      bail!("pointer-scale must be a finite number greater than 0");
    }
    if !self.android_pointer_gain.is_finite() || self.android_pointer_gain <= 0.0 {
      bail!("android-pointer-gain must be a finite number greater than 0");
    }
    if self.poll_interval_ms == 0 {
      bail!("poll-interval-ms must be greater than 0");
    }
    if self.adb_binary.is_empty() {
      bail!("adb-binary must not be empty");
    }
    if let Some(address) = &self.network_address {
      validate_network_address(address)?;
    }
    if let Some(serial) = &self.wired_serial
      && (serial.trim().is_empty() || self.usb_aoa.is_some())
    {
      bail!("use wired-serial only for a pinned phone without [usb-aoa]");
    }
    if let Some(usb) = &self.usb_aoa {
      if !cfg!(any(target_os = "linux", target_os = "macos")) {
        bail!("usb-aoa requires Linux or macOS");
      }
      if self.network_address.is_some()
        && self.effective_serial() != self.network_address.as_deref()
      {
        bail!("scrcpy.serial must not override the configured wireless phone with usb-aoa");
      }
      if usb.vendor_id == 0 || usb.serial.trim().is_empty() {
        bail!("usb-aoa requires a USB vendor-id and serial");
      }
      if i64::from(self.release_pixels) >= i64::from(usb.width.min(usb.height)) {
        bail!("usb-aoa width and height must be larger than release-pixels");
      }
    }
    if self.scrcpy.binary.is_empty() {
      bail!("scrcpy.binary must not be empty");
    }
    if let Some(width) = self.android_width
      && width <= 0
    {
      bail!("android-width must be greater than 0 when set");
    }
    if let Some(height) = self.android_height
      && height <= 0
    {
      bail!("android-height must be greater than 0 when set");
    }
    if self.android_width.is_some() != self.android_height.is_some() {
      bail!("android-width and android-height must be set together");
    }
    if let (Some(width), Some(height)) = (self.android_width, self.android_height) {
      let release_pixels = i32::try_from(self.release_pixels)
        .context("release-pixels is too large for Android geometry")?;
      if release_pixels >= width || release_pixels >= height {
        bail!("release-pixels must be smaller than android-width and android-height");
      }
    }

    Ok(())
  }

  /// The adb/scrcpy `-s`/`--serial` value to target: an explicit serial
  /// takes precedence, falling back to the network address once connected.
  pub fn effective_serial(&self) -> Option<&str> {
    self
      .scrcpy
      .serial
      .as_deref()
      .or(self.network_address.as_deref())
  }
}

fn default_config_path() -> Option<PathBuf> {
  dirs::config_dir().map(|dir| dir.join("android-kvm/config.toml"))
}

fn validate_network_address(address: &str) -> Result<()> {
  // ADB resolves the TLS service instance even after Android changes its port.
  if let Some(instance) = address.strip_suffix("._adb-tls-connect._tcp")
    && !instance.is_empty()
    && instance
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
  {
    return Ok(());
  }
  let (host, port) = address.rsplit_once(':').with_context(|| {
    format!("network-address {address:?} must be host:port or an ADB TLS service name")
  })?;
  if host.is_empty() {
    bail!("network-address {address:?} must have a non-empty host");
  }
  let port: u16 = port
    .parse()
    .with_context(|| format!("network-address {address:?} has an invalid port"))?;
  if port == 0 {
    bail!("network-address {address:?} port must be greater than 0");
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_kebab_case_audio_always_on() {
    let config: Config = toml::from_str(
      r#"
android-edge = "left"
audio-always-on = false
"#,
    )
    .unwrap();

    assert_eq!(config.android_edge, Edge::Left);
    assert!(!config.audio_always_on);
  }

  #[test]
  fn defaults_audio_to_always_on() {
    assert!(Config::default().audio_always_on);
  }

  #[test]
  fn parses_kebab_case_power_options() {
    let config: Config = toml::from_str(
      r#"
keep-awake-while-connected = false
power-on-on-connect = true
"#,
    )
    .unwrap();

    assert!(!config.keep_awake_while_connected);
    assert!(config.power_on_on_connect);
  }

  #[test]
  fn defaults_to_keep_awake_without_power_on() {
    let config = Config::default();

    assert!(config.keep_awake_while_connected);
    assert!(!config.power_on_on_connect);
  }

  #[test]
  fn rejects_zero_activation_pixels() {
    let config = Config {
      activation_pixels: 0,
      ..Config::default()
    };

    assert!(config.validate().is_err());
  }

  #[test]
  fn accepts_host_port_network_address() {
    let config = Config {
      network_address: Some("192.168.1.23:5555".to_string()),
      ..Config::default()
    };

    assert!(config.validate().is_ok());
  }

  #[test]
  fn wireless_debugging_uses_the_connect_service_not_the_pairing_service() {
    let name = "adb-serial-random._adb-tls-connect._tcp";
    let config = Config {
      network_address: Some(name.to_string()),
      ..Config::default()
    };
    config.validate().unwrap();
    assert_eq!(config.effective_serial(), Some(name));
    assert!(validate_network_address("._adb-tls-connect._tcp").is_err());
    assert!(validate_network_address("adb-serial-random._adb-tls-pairing._tcp").is_err());
  }

  #[cfg(any(target_os = "linux", target_os = "macos"))]
  #[test]
  fn usb_aoa_needs_a_pinned_phone_and_bounds_but_not_wireless_debugging() {
    let mut config: Config = toml::from_str(
      r#"
network-address = "adb-serial-random._adb-tls-connect._tcp"
[usb-aoa]
vendor-id = 0x04e8
serial = "serial"
width = 2184
height = 1968
"#,
    )
    .unwrap();
    config.validate().unwrap();
    assert_eq!(
      config.effective_serial(),
      Some("adb-serial-random._adb-tls-connect._tcp")
    );
    assert!(config.android_width.is_none());
    config.scrcpy.serial = Some("other-phone".into());
    assert!(config.validate().is_err());
    config.scrcpy.serial = None;
    config.network_address = None;
    config.validate().unwrap();
    config.usb_aoa.as_mut().unwrap().height = 4;
    assert!(config.validate().is_err());
    config.usb_aoa.as_mut().unwrap().height = 1968;
    config.usb_aoa.as_mut().unwrap().serial.clear();
    assert!(config.validate().is_err());
  }

  #[test]
  fn named_devices_do_not_inherit_each_others_transports() {
    let profiles = r#"
clipboard = false
android-edge = "bottom"
[devices.Fold]
serial = "first"
network-address = "fold.local:37123"
vendor-id = 0x04e8
width = 2184
height = 1968
[devices.Tablet]
serial = "second"
"#;
    let resolve = |selection: &str| {
      toml::from_str::<Setup>(&format!("{selection}\n{profiles}"))
        .unwrap()
        .resolve()
    };
    let fold = resolve("device = 'Fold'").unwrap();
    assert_eq!(fold.phone_serial(), Some("first"));
    assert_eq!(fold.network_address.as_deref(), Some("fold.local:37123"));
    assert_eq!(fold.usb_aoa.unwrap().width, 2184);
    let tablet = resolve("device = 'Tablet'").unwrap();
    assert_eq!(tablet.phone_serial(), Some("second"));
    assert!(tablet.network_address.is_none() && tablet.usb_aoa.is_none());
    assert_eq!(tablet.android_edge, Edge::Bottom);
    assert!(!tablet.clipboard);
    assert!(resolve("").is_err());
    assert!(resolve("device = 'Missing'").is_err());
    assert!(resolve("device = 'Tablet'\nnetwork-address = 'fold.local:37123'").is_err());
  }

  #[test]
  fn rejects_network_address_without_port() {
    let config = Config {
      network_address: Some("192.168.1.23".to_string()),
      ..Config::default()
    };

    assert!(config.validate().is_err());
  }

  #[test]
  fn rejects_network_address_with_zero_port() {
    let config = Config {
      network_address: Some("192.168.1.23:0".to_string()),
      ..Config::default()
    };

    assert!(config.validate().is_err());
  }

  #[test]
  fn effective_serial_prefers_explicit_serial_over_network_address() {
    let mut config = Config {
      network_address: Some("192.168.1.23:5555".to_string()),
      ..Config::default()
    };
    config.scrcpy.serial = Some("usb-serial".to_string());

    assert_eq!(config.effective_serial(), Some("usb-serial"));
  }

  #[test]
  fn effective_serial_falls_back_to_network_address() {
    let config = Config {
      network_address: Some("192.168.1.23:5555".to_string()),
      ..Config::default()
    };

    assert_eq!(config.effective_serial(), Some("192.168.1.23:5555"));
  }

  #[test]
  fn rejects_non_positive_pointer_scale() {
    let config = Config {
      pointer_scale: 0.0,
      ..Config::default()
    };

    assert!(config.validate().is_err());
  }

  #[test]
  fn rejects_release_pixels_outside_configured_device_bounds() {
    let config = Config {
      android_width: Some(100),
      android_height: Some(200),
      release_pixels: 100,
      ..Config::default()
    };

    assert!(config.validate().is_err());
  }
}
