#[cfg(any(target_os = "linux", target_os = "macos"))]
mod aoa;
mod clipboard;
mod config;
mod edge;
mod hid;
mod runtime;
mod scrcpy;
mod scrcpy_control;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing::info;
use tracing_subscriber::{EnvFilter, fmt};

use crate::config::Config;
use crate::edge::Edge;
use crate::runtime::Runtime;
use crate::scrcpy::ScrcpyBackend;

#[derive(Debug, Parser)]
#[command(version, about = "USB Android software KVM, backed by scrcpy")]
struct Cli {
  #[arg(short, long, value_name = "PATH")]
  config: Option<PathBuf>,

  /// Override which host edge leads to the Android device.
  #[arg(long, value_name = "EDGE")]
  android_edge: Option<Edge>,

  #[command(subcommand)]
  command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
  /// Watch the screen edge for swipes to Android.
  Daemon {
    #[command(flatten)]
    options: runtime::DaemonOptions,
    /// Preview the selected transport without capturing input.
    #[arg(long)]
    dry_run: bool,
  },
  /// Print the resolved configuration.
  PrintConfig,
  /// Validate dependencies and configuration.
  Check {
    /// Briefly register and release both USB HID devices without ADB or host capture.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[arg(long)]
    usb_aoa: bool,
  },
}

fn main() -> Result<()> {
  init_logging();

  let cli = Cli::parse();
  let mut config = Config::load(cli.config.as_deref())?;
  if let Some(android_edge) = cli.android_edge {
    config.android_edge = android_edge;
  }
  config.validate()?;

  match cli.command {
    Command::Daemon { dry_run, options } => {
      let runtime = Runtime::new(config, options)?;
      if dry_run {
        println!("{}", runtime.command_preview());
        return Ok(());
      }
      runtime.run().context("android-kvm runtime failed")
    }
    Command::PrintConfig => {
      println!("{}", toml::to_string_pretty(&config)?);
      Ok(())
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Command::Check { usb_aoa: true } => {
      let usb = config
        .usb_aoa
        .as_ref()
        .context("configure [usb-aoa] first")?;
      drop(aoa::UsbAoa::open(usb)?);
      info!("USB AOA keyboard and mouse accepted neutral reports");
      Ok(())
    }
    Command::Check { .. } => {
      ScrcpyBackend::new(config.scrcpy).check()?;
      info!("dependency check passed");
      Ok(())
    }
  }
}

fn init_logging() {
  let filter =
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("android_kvm=info"));

  fmt()
    .compact()
    .with_env_filter(filter)
    .with_target(false)
    .init();
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn rejects_automatic_transport_fallback() {
    assert!(Cli::try_parse_from(["android-kvm", "daemon", "--mode", "auto"]).is_err());
  }

  #[test]
  fn parses_android_edge_override() {
    let cli = Cli::try_parse_from(["android-kvm", "--android-edge", "left", "daemon"]).unwrap();

    assert_eq!(cli.android_edge, Some(Edge::Left));
  }
}
