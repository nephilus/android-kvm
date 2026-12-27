//! Android Open Accessory 2.0 HID uses only endpoint zero. Do not switch USB
//! configurations, claim interfaces, or interrupt file transfer/tethering.
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use nusb::hotplug::{HotplugEvent, HotplugWatch};
use nusb::transfer::{ControlOut, ControlType, Recipient, TransferError};
use nusb::{Device, DeviceId, MaybeFuture};
use tracing::warn;

use crate::config::UsbAoaConfig;
use crate::hid::{
  HID_ID_KEYBOARD, HID_ID_MOUSE, HidTransport, KEYBOARD_REPORT_DESC, MOUSE_REPORT_DESC,
};

// https://source.android.com/docs/core/interaction/accessories/aoa2#hid-support
const REGISTER_HID: u8 = 54;
const UNREGISTER_HID: u8 = 55;
const SET_HID_REPORT_DESC: u8 = 56;
const SEND_HID_EVENT: u8 = 57;
const DEVICES: [(u16, &[u8]); 2] = [
  (HID_ID_MOUSE, MOUSE_REPORT_DESC),
  (HID_ID_KEYBOARD, KEYBOARD_REPORT_DESC),
];

pub struct UsbAoa {
  hid: AoaHid<Device>,
  id: DeviceId,
  watch: HotplugWatch,
}

impl UsbAoa {
  pub fn open(config: &UsbAoaConfig) -> Result<Self> {
    // Subscribe before enumerating so unplug during registration isn't lost.
    let watch = nusb::watch_devices().context("could not monitor USB disconnects")?;
    let mut devices = nusb::list_devices()
      .wait()?
      .filter(|d| d.vendor_id() == config.vendor_id && d.serial_number() == Some(&config.serial));
    let info = devices
      .next()
      .context("configured USB phone not found; check the data cable and USB data access")?;
    ensure!(
      devices.next().is_none(),
      "multiple USB devices match usb-aoa; refusing to forward input"
    );
    let device = info
      .open()
      .wait()
      .context("could not open USB phone; check USB permissions")?;
    // SuperSpeed encodes bMaxPacketSize0 as an exponent; USB 2 uses bytes.
    let packet_size = match device.device_descriptor().max_packet_size_0() {
      9 => 512,
      size @ (8 | 16 | 32 | 64) => usize::from(size),
      size => anyhow::bail!("invalid USB control endpoint packet size: {size}"),
    };
    let mut hid = AoaHid::register(device, packet_size)?;
    // Android schedules HID creation on a workqueue after receiving the
    // descriptors. Let InputReader attach before homing the pointer.
    std::thread::sleep(Duration::from_millis(75));
    hid.send_report(HID_ID_MOUSE, &[0; 5])?;
    hid.send_report(HID_ID_KEYBOARD, &[0; 8])?;
    Ok(Self {
      hid,
      id: info.id(),
      watch,
    })
  }

  pub async fn disconnected(&mut self) {
    while let Some(event) = self.watch.next().await {
      if matches!(event, HotplugEvent::Disconnected(id) if id == self.id) {
        return;
      }
    }
  }
}

impl HidTransport for UsbAoa {
  fn send_report(&mut self, id: u16, data: &[u8]) -> Result<()> {
    self.hid.send_report(id, data)
  }
}

trait UsbOut {
  fn write(&self, transfer: ControlOut<'_>) -> Result<(), TransferError>;
}

impl UsbOut for Device {
  fn write(&self, transfer: ControlOut<'_>) -> Result<(), TransferError> {
    self
      .control_out(transfer, Duration::from_millis(250))
      .wait()
  }
}

struct AoaHid<D: UsbOut> {
  device: D,
  registered: usize,
}

impl<D: UsbOut> AoaHid<D> {
  fn register(device: D, packet_size: usize) -> Result<Self> {
    let mut hid = Self {
      device,
      registered: 0,
    };
    for (id, desc) in DEVICES {
      hid
        .request(REGISTER_HID, id, desc.len() as u16, &[])
        .context("USB phone rejected AOA HID registration")?;
      // Even a partially uploaded descriptor must be unregistered on error.
      hid.registered += 1;
      for (i, chunk) in desc.chunks(packet_size).enumerate() {
        hid
          .request(SET_HID_REPORT_DESC, id, (i * packet_size) as u16, chunk)
          .context("USB phone rejected AOA HID descriptor")?;
      }
    }
    Ok(hid)
  }

  fn request(&self, request: u8, id: u16, index: u16, data: &[u8]) -> Result<(), TransferError> {
    self.device.write(ControlOut {
      control_type: ControlType::Vendor,
      recipient: Recipient::Device,
      request,
      // Use scrcpy's low IDs directly. The Fold stalls REGISTER_HID with high IDs.
      value: id,
      index,
      data,
    })
  }
}

impl<D: UsbOut> HidTransport for AoaHid<D> {
  fn send_report(&mut self, id: u16, data: &[u8]) -> Result<()> {
    self
      .request(SEND_HID_EVENT, id, 0, data)
      .context("USB AOA input transfer failed")
  }
}

impl<D: UsbOut> Drop for AoaHid<D> {
  fn drop(&mut self) {
    for &(id, _) in DEVICES[..self.registered].iter().rev() {
      match self.request(UNREGISTER_HID, id, 0, &[]) {
        Ok(()) => {}
        Err(TransferError::Disconnected) => break,
        Err(error) => warn!(%error, id, "could not remove USB AOA HID"),
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::cell::RefCell;

  use super::*;
  use crate::hid::{HidControl, MouseButton};

  #[derive(Debug, PartialEq)]
  struct Packet(u8, u16, u16, Vec<u8>);

  #[derive(Default)]
  struct Bus {
    packets: RefCell<Vec<Packet>>,
    fail_at: Option<usize>,
  }

  impl UsbOut for &Bus {
    fn write(&self, t: ControlOut<'_>) -> Result<(), TransferError> {
      assert!(matches!(t.control_type, ControlType::Vendor));
      assert!(matches!(t.recipient, Recipient::Device));
      let mut packets = self.packets.borrow_mut();
      packets.push(Packet(t.request, t.value, t.index, t.data.to_vec()));
      if self.fail_at == Some(packets.len()) {
        return Err(TransferError::Stall);
      }
      Ok(())
    }
  }

  #[test]
  fn usb_hid_sends_unframed_drag_scroll_and_modified_keys_then_removes_both_devices() {
    let bus = Bus::default();
    let mut hid = HidControl::new(AoaHid::register(&bus, 64).unwrap());
    hid.set_mouse_button(MouseButton::Left, true).unwrap();
    hid.move_mouse(128, -4).unwrap();
    hid.scroll_mouse(-1, 2).unwrap();
    hid.set_mouse_button(MouseButton::Left, false).unwrap();
    hid.set_key(42, true).unwrap();
    hid.set_key(30, true).unwrap();
    hid.set_key(30, false).unwrap();
    hid.set_key(42, false).unwrap();
    drop(hid);

    let mouse = 2;
    let keyboard = 1;
    assert_eq!(
      bus.packets.into_inner(),
      [
        Packet(54, mouse, MOUSE_REPORT_DESC.len() as u16, vec![]),
        Packet(56, mouse, 0, MOUSE_REPORT_DESC[..64].to_vec()),
        Packet(56, mouse, 64, MOUSE_REPORT_DESC[64..].to_vec()),
        Packet(54, keyboard, KEYBOARD_REPORT_DESC.len() as u16, vec![]),
        Packet(56, keyboard, 0, KEYBOARD_REPORT_DESC.to_vec()),
        Packet(57, mouse, 0, vec![1, 0, 0, 0, 0]),
        Packet(57, mouse, 0, vec![1, 64, 254, 0, 0]),
        Packet(57, mouse, 0, vec![1, 64, 254, 0, 0]),
        Packet(57, mouse, 0, vec![1, 0, 0, 2, 255]),
        Packet(57, mouse, 0, vec![0; 5]),
        Packet(57, keyboard, 0, vec![2, 0, 0, 0, 0, 0, 0, 0]),
        Packet(57, keyboard, 0, vec![2, 0, 4, 0, 0, 0, 0, 0]),
        Packet(57, keyboard, 0, vec![2, 0, 0, 0, 0, 0, 0, 0]),
        Packet(57, keyboard, 0, vec![0; 8]),
        Packet(55, keyboard, 0, vec![]),
        Packet(55, mouse, 0, vec![]),
      ]
    );
  }

  #[test]
  fn failed_setup_removes_only_registered_devices_including_partial_descriptors() {
    let mouse = HID_ID_MOUSE;
    let keyboard = HID_ID_KEYBOARD;
    for (fail_at, removed) in [
      (1, vec![]),
      (2, vec![mouse]),
      (3, vec![mouse]),
      (4, vec![keyboard, mouse]),
    ] {
      let bus = Bus {
        fail_at: Some(fail_at),
        ..Bus::default()
      };
      assert!(AoaHid::register(&bus, 512).is_err());
      let packets = bus.packets.into_inner();
      assert_eq!(
        packets[fail_at..],
        removed
          .into_iter()
          .map(|id| Packet(55, id, 0, vec![]))
          .collect::<Vec<_>>()
      );
    }
  }
}
