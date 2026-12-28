//! Plain text on the scrcpy control channel. No clipboard access on focus entry.
use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{debug, warn};

const MAX_MESSAGE: usize = 1 << 18;
const SET_HEADER: usize = 14;
const WAYLAND_TIMEOUT: Duration = Duration::from_secs(1);

// SET_CLIPBOARD with sequence=0 (no ack) and paste=false. The ordinary UHID
// Ctrl+V follows on the same ordered stream, so Android pastes exactly once.
fn set_message(mut message: Vec<u8>) -> Result<Vec<u8>> {
  let text = &message[SET_HEADER..];
  ensure!(message.len() <= MAX_MESSAGE, "clipboard text too large");
  ensure!(!text.is_empty() && valid_text(text), "expected UTF-8 text");
  let len = text.len() as u32;
  message[0] = 9;
  message[10..14].copy_from_slice(&len.to_be_bytes());
  Ok(message)
}

fn valid_text(bytes: &[u8]) -> bool {
  !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

async fn read_host() -> Result<Vec<u8>> {
  let mut child = Command::new("wl-paste")
    .args(["--no-newline", "--type", "text"])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true)
    .spawn()
    .context("could not start wl-paste")?;
  let mut message = vec![0; SET_HEADER];
  child
    .stdout
    .take()
    .unwrap()
    .take((MAX_MESSAGE - SET_HEADER + 1) as u64)
    .read_to_end(&mut message)
    .await?;
  let message = set_message(message)?;
  ensure!(child.wait().await?.success(), "wl-paste failed");
  Ok(message)
}

/// Suppress the keystroke on a failed read rather than pasting stale phone text.
pub async fn before_paste(writer: &mut impl Write) -> Result<bool> {
  match timeout(WAYLAND_TIMEOUT, read_host()).await {
    Ok(Ok(message)) => {
      writer.write_all(&message)?;
      Ok(true)
    }
    Ok(Err(error)) => {
      warn!(%error, "skipping clipboard paste");
      Ok(false)
    }
    Err(_) => {
      warn!("desktop clipboard owner did not respond");
      Ok(false)
    }
  }
}

async fn write_host(text: &[u8]) -> Result<()> {
  let mut child = Command::new("wl-copy")
    .args(["--type", "text/plain;charset=utf-8"])
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .kill_on_drop(true)
    .spawn()
    .context("could not start wl-copy")?;
  child.stdin.take().unwrap().write_all(text).await?;
  ensure!(child.wait().await?.success(), "wl-copy failed");
  Ok(())
}

fn receive(mut reader: impl Read, enabled: bool, tx: mpsc::Sender<Vec<u8>>) -> Result<()> {
  loop {
    let mut header = [0; 5];
    reader.read_exact(&mut header)?;
    let skip = match header[0] {
      0 => {
        let len = u32::from_be_bytes(header[1..].try_into().unwrap()) as usize;
        ensure!(
          len <= MAX_MESSAGE - header.len(),
          "oversized clipboard frame"
        );
        if enabled && len != 0 {
          let mut text = vec![0; len];
          reader.read_exact(&mut text)?;
          if valid_text(&text) && tx.blocking_send(text).is_err() {
            return Ok(());
          }
          continue;
        }
        len as u64
      }
      1 => 4, // remaining bytes of the 8-byte clipboard acknowledgement
      2 => u16::from_be_bytes([header[3], header[4]]) as u64, // UHID output (e.g. LEDs)
      _ => bail!("unknown scrcpy device message"),
    };
    let copied = io::copy(&mut reader.by_ref().take(skip), &mut io::sink())?;
    ensure!(copied == skip, "truncated scrcpy device message");
  }
}

// The synchronous HID writer shares this socket. A blocking reader avoids
// changing its file flags and keeps partial frames across input events. Closing
// the socket unblocks it; dropping the sender signals disconnect even at idle.
pub fn listen(stream: TcpStream, enabled: bool) -> JoinHandle<()> {
  let (tx, mut rx) = mpsc::channel(1);
  tokio::task::spawn_blocking(move || {
    if let Err(error) = receive(BufReader::new(stream), enabled, tx) {
      debug!(%error, "scrcpy control stream ended");
    }
  });
  tokio::spawn(async move {
    while let Some(text) = rx.recv().await {
      match timeout(WAYLAND_TIMEOUT, write_host(&text)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => warn!(%error, "could not copy from Android"),
        Err(_) => warn!("desktop clipboard write timed out"),
      }
    }
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn paste_preserves_utf8_and_trailing_newlines_without_injecting_an_extra_key() {
    let mut message = vec![0; SET_HEADER];
    message.extend_from_slice("a\nΔ\n".as_bytes());
    assert_eq!(
      set_message(message).unwrap(),
      b"\x09\0\0\0\0\0\0\0\0\0\0\0\0\x05a\n\xce\x94\n"
    );
    for text in [&b""[..], b"a\0b", b"\xff"] {
      let mut message = vec![0; SET_HEADER];
      message.extend_from_slice(text);
      assert!(set_message(message).is_err());
    }
    assert!(set_message(vec![b'a'; MAX_MESSAGE + 1]).is_err());
  }

  #[test]
  fn interleaved_hid_and_ack_frames_never_become_clipboard_text() {
    let input = b"\x02\0\x01\0\x02ab\x01\0\0\0\0\0\0\0\x01\0\0\0\0\x03hi\n";
    for enabled in [false, true] {
      let (tx, mut rx) = mpsc::channel(2);
      let error = receive(&input[..], enabled, tx).unwrap_err();
      assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::UnexpectedEof
      );
      if enabled {
        assert_eq!(rx.blocking_recv().unwrap(), b"hi\n");
      }
      assert_eq!(rx.blocking_recv(), None);
    }
  }

  #[test]
  fn truncated_or_oversized_android_text_is_not_published() {
    for bytes in [
      &b"\0\0\0\0\x05x"[..],
      b"\0\xff\xff\xff\xff",
      b"\0\0\0\0\x01\xff",
    ] {
      let (tx, mut rx) = mpsc::channel(1);
      assert!(receive(bytes, true, tx).is_err());
      assert_eq!(rx.blocking_recv(), None);
    }
  }
}
