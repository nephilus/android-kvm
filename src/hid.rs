use anyhow::Result;
use keycode::{KeyMap, KeyMapping, KeyState, KeyboardState};

pub const HID_ID_KEYBOARD: u16 = 1;
pub const HID_ID_MOUSE: u16 = 2;
const KEYBOARD_ROLLOVER: usize = 6;

pub const MOUSE_REPORT_DESC: &[u8] = &[
  0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19, 0x01, 0x29, 0x05,
  0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81, 0x01,
  0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x03,
  0x81, 0x06, 0x05, 0x0C, 0x0A, 0x38, 0x02, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81,
  0x06, 0xC0, 0xC0,
];

pub const KEYBOARD_REPORT_DESC: &[u8] = &[
  0x05, 0x01, 0x09, 0x06, 0xA1, 0x01, 0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, 0x15, 0x00, 0x25, 0x01,
  0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x75, 0x08, 0x95, 0x01, 0x81, 0x01, 0x05, 0x08, 0x19, 0x01,
  0x29, 0x05, 0x75, 0x01, 0x95, 0x05, 0x91, 0x02, 0x75, 0x03, 0x95, 0x01, 0x91, 0x01, 0x05, 0x07,
  0x19, 0x00, 0x29, 0x65, 0x15, 0x00, 0x25, 0x65, 0x75, 0x08, 0x95, 0x06, 0x81, 0x00, 0xC0,
];

pub trait HidTransport {
  fn send_report(&mut self, id: u16, data: &[u8]) -> Result<()>;
}

pub struct HidControl<T> {
  pub transport: T,
  buttons: u8,
  keyboard: KeyboardState,
}

impl<T: HidTransport> HidControl<T> {
  pub fn new(transport: T) -> Self {
    Self {
      transport,
      buttons: 0,
      keyboard: KeyboardState::new(Some(KEYBOARD_ROLLOVER)),
    }
  }

  pub fn move_mouse(&mut self, dx: i32, dy: i32) -> Result<()> {
    for (dx, dy) in split_motion(dx, dy) {
      self
        .transport
        .send_report(HID_ID_MOUSE, &[self.buttons, dx as u8, dy as u8, 0, 0])?;
    }
    Ok(())
  }

  pub fn set_mouse_button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
    if pressed {
      self.buttons |= button.bit();
    } else {
      self.buttons &= !button.bit();
    }
    self
      .transport
      .send_report(HID_ID_MOUSE, &[self.buttons, 0, 0, 0, 0])
  }

  pub fn scroll_mouse(&mut self, hscroll: i32, vscroll: i32) -> Result<()> {
    for (hscroll, vscroll) in split_motion(hscroll, vscroll) {
      self.transport.send_report(
        HID_ID_MOUSE,
        &[self.buttons, 0, 0, vscroll as u8, hscroll as u8],
      )?;
    }
    Ok(())
  }

  pub fn ctrl_only(&mut self) -> bool {
    // Left and right Control are bits 0 and 4 in a boot keyboard report.
    matches!(
      self.keyboard.usb_input_report(),
      [0x01 | 0x10 | 0x11, 0, 0, ..]
    )
  }

  pub fn set_key(&mut self, linux_key: u32, pressed: bool) -> Result<()> {
    let Some(key) = keyboard_key(linux_key) else {
      return Ok(());
    };
    self.keyboard.update_key(
      key,
      if pressed {
        KeyState::Pressed
      } else {
        KeyState::Released
      },
    );
    self
      .transport
      .send_report(HID_ID_KEYBOARD, self.keyboard.usb_input_report())
  }
}

fn keyboard_key(linux_key: u32) -> Option<KeyMap> {
  let linux_key = u16::try_from(linux_key).ok()?;
  KeyMap::from_key_mapping(KeyMapping::Evdev(linux_key)).ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MouseButton {
  Left = 0,
  Right = 1,
  Middle = 2,
  Back = 3,
  Forward = 4,
}

impl MouseButton {
  fn bit(self) -> u8 {
    1 << self as u8
  }
}

fn split_motion(mut dx: i32, mut dy: i32) -> impl Iterator<Item = (i8, i8)> {
  let steps = dx.unsigned_abs().max(dy.unsigned_abs()).div_ceil(127) as i32;
  (1..=steps).rev().map(move |remaining| {
    let x = dx / remaining;
    let y = dy / remaining;
    dx -= x;
    dy -= y;
    (x as i8, y as i8)
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn splits_large_motion() {
    let parts = split_motion(300, -300).collect::<Vec<_>>();

    assert!(parts.len() > 1);
    assert_eq!(parts.iter().map(|(x, _)| *x as i32).sum::<i32>(), 300);
    assert_eq!(parts.iter().map(|(_, y)| *y as i32).sum::<i32>(), -300);
  }

  #[test]
  fn split_motion_preserves_small_diagonal_component() {
    let mut total = (0, 0);
    for (x, y) in split_motion(-2, 508) {
      total.0 += i32::from(x);
      total.1 += i32::from(y);
    }
    assert_eq!(total, (-2, 508));
  }

  #[test]
  fn split_motion_keeps_exact_i8_boundaries_in_one_report() {
    assert_eq!(
      split_motion(127, -127).collect::<Vec<_>>(),
      vec![(127, -127)]
    );
  }

  #[test]
  fn split_motion_splits_just_past_i8_boundaries() {
    let positive = split_motion(128, 0).collect::<Vec<_>>();
    let negative = split_motion(-128, 0).collect::<Vec<_>>();

    assert_eq!(positive, vec![(64, 0), (64, 0)]);
    assert_eq!(positive.iter().map(|(x, _)| *x as i32).sum::<i32>(), 128);
    assert_eq!(negative, vec![(-64, 0), (-64, 0)]);
  }
}
