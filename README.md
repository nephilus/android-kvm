<div id="top">
  <div align="center">
    <h1>android-kvm</h1>
    <strong>Share a keyboard and mouse with Android over USB AOA, USB ADB or wireless ADB.</strong>
  </div>
</div>

<div align="center">
    <a href="https://github.com/DivitMittal/android-kvm">
        <img src="https://img.shields.io/github/repo-size/DivitMittal/android-kvm?style=for-the-badge&logo=github" alt="repo-size"/>
    </a>
    <a href="https://github.com/DivitMittal/android-kvm/blob/main/LICENSE">
        <img src="https://img.shields.io/static/v1.svg?style=for-the-badge&label=License&message=GPL--3.0--or--later&logo=unlicense" alt="license"/>
    </a>
</div>

---

<div align="center">
    <a href="https://github.com/DivitMittal/android-kvm/actions/workflows/flake-check.yml">
        <img src="https://github.com/DivitMittal/android-kvm/actions/workflows/flake-check.yml/badge.svg" alt="Nix Flake Check"/>
    </a>
    <a href="https://github.com/DivitMittal/android-kvm/actions/workflows/flake-lock-update.yml">
        <img src="https://github.com/DivitMittal/android-kvm/actions/workflows/flake-lock-update.yml/badge.svg" alt="Update Flake Lock"/>
    </a>
</div>

---

## Contents

- [Model](#model)
- [Data path](#data-path)
- [Guarantees](#guarantees)
- [Platforms](#platforms)
- [Operation](#operation)
  - [Install on Omarchy](#install-on-omarchy)
  - [Update the daemon](#update-the-daemon)
  - [USB without debugging](#usb-without-debugging)
  - [ADB and clipboard](#adb-and-clipboard)
  - [Multiple phones](#multiple-phones)
  - [Omarchy bar widget](#omarchy-bar-widget)
- [Constraints](#constraints)
- [License](#license)

---

## Model

An edge-triggered software KVM that treats an Android device as an adjacent
display. Host input is captured at the compositor or OS layer and injected as
virtual HID devices over [ADB](https://developer.android.com/tools/adb) or USB AOA, with no app installed on the device. It keeps
[lan-mouse](https://github.com/feschber/lan-mouse)'s interaction model and
replaces the peer with [scrcpy](https://github.com/Genymobile/scrcpy)'s control
channel.

## Data path

```mermaid
flowchart LR
  cap["host capture<br/>lan-mouse crates"] --> sw{"outward swipe<br/>past threshold"}
  sw -- "no" --> host["host keeps input"]
  sw -- "yes" --> focus["Android focus"]
  focus --> hid["UHID reports"] --> sock["scrcpy control socket"] --> dev["Android"]
  focus --> usb["USB AOA"] --> dev
  focus --> vp["virtual pointer bounds"] -- "return edge" --> host
  aud["audio-only scrcpy"] -. "optional" .-> host
```

- **Direct protocol implementation.** The daemon starts the scrcpy server itself, owns the control socket, and serialises [UHID](https://docs.kernel.org/hid/uhid.html) create, input and destroy messages with its own report descriptors.
- **Dead reckoning.** Android does not report its pointer position, so a bounded virtual pointer tracks it for return-edge detection.
- **Split audio.** Playback uses a second, control-less process, so it cannot contend for input.

## Guarantees

- Resting at an edge never transfers focus. Activation needs deliberate outward motion.
- Capture is released even when device-side cleanup fails.
- The device's stay-awake setting is restored to its previous value, including when it was unset.
- Commands are spawned with discrete arguments and never through a shell string.

State transitions, wire encoding and cleanup are unit-tested against fake capture
and device backends.

## Platforms

| Host | Capture backend | Packaging |
| --- | --- | --- |
| Linux, Wayland | Layer shell or the [input-capture portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.InputCapture.html) | x86-64 binary, Nix |
| Linux, X11 | X11 | x86-64 binary, Nix |
| macOS | Native, needs Accessibility and Input Monitoring | Nix, Intel and Apple Silicon |
| Windows | Native | Cargo only |

## Operation

On Linux x86-64, [install the release](#install-on-omarchy) without Rust
or a source checkout. To build from source, use this fork's
`feat/usb-aoa-fallback` branch with `cargo build --release --locked` or Nix:

```sh
nix run . -- check              # ADB dependencies
nix run . -- daemon --dry-run   # preview, no capture
nix run . -- daemon
```

The flake exports a package and a [Home Manager](https://github.com/nix-community/home-manager) module. Options are listed in the
[configuration reference](https://github.com/DivitMittal/android-kvm/wiki/Configuration).

### Install on Omarchy

The [latest release](https://github.com/nephilus/android-kvm/releases/latest)
includes the Linux x86-64 daemon, updater, user service and SHA-256 checksums.
The service already includes the Omarchy settings. The following commands
are for a **new install** with Bash, curl, coreutils and systemd:

```bash
(
  set -euo pipefail
  unit="$HOME/.config/systemd/user/android-kvm.service"
  if [[ -e $unit || -L $unit || -d $unit.d ]]; then
    echo "Existing service found. See the migration instructions first." >&2
    exit 1
  fi
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  cd "$tmp"
  for file in SHA256SUMS android-kvm-update android-kvm.service; do
    curl --proto '=https' -fsSL --max-time 60 -o "$file" \
      "https://github.com/nephilus/android-kvm/releases/latest/download/$file"
  done
  for file in android-kvm-update android-kvm.service; do
    hash=$(awk -v file="$file" '$2 == file {print $1}' SHA256SUMS)
    [[ $hash =~ ^[a-f0-9]{64}$ ]]
    printf '%s  %s\n' "$hash" "$file" | sha256sum --check -
  done
  install -Dm755 android-kvm-update "$HOME/.local/bin/android-kvm-update"
  install -Dm644 android-kvm.service "$unit"
  systemctl --user daemon-reload
  "$HOME/.local/bin/android-kvm-update"
)
```

Install the [widget](#omarchy-bar-widget), add a phone and select a mode.
The service stays off until you start it. To start USB AOA at login after
configuring an AOA phone, run `systemctl --user enable --now android-kvm.service`.

**Migrating from a source build:** Switch KVM **Off** first. Back up the old
`~/.config/systemd/user/android-kvm.service` and its `.service.d` directory
outside the systemd unit directory, then run the installation above. Review
and reapply any custom settings, but don't reinstall the `omarchy.conf`
symlink. Phone profiles and ADB trust are independent of the executable.

### Update the daemon

```sh
android-kvm-update
```

Run this from the laptop, not while controlling the phone. It checks the
latest stable release, skips an identical binary and verifies the checksum
before replacing `~/.local/bin/android-kvm`. An active service restarts in
the same mode. If the new daemon cannot register its screen edge, the updater
restores the previous binary. **Off** stays off. Nothing polls for updates.
The command needs `flock` (util-linux) and `~/.local/bin` on `PATH`.

To publish a new version from the fork, bump the Cargo package version and
lockfile, then push a matching `vMAJOR.MINOR.PATCH` tag from the release
commit. The release workflow tests the daemon and publishes the four files.

### USB without debugging

On Linux and macOS, add the phone's USB vendor ID, USB serial and display size
to `~/.config/android-kvm/config.toml`. Only add `network-address` if you also
want to use an already paired wireless ADB target:

```toml
network-address = "192.168.1.10:37123"

[usb-aoa]
vendor-id = 0x04e8
serial = "YOUR_PHONE_USB_SERIAL"
width = 2184
height = 1968
```

Connect an unlocked phone with a data cable. `android-kvm check --usb-aoa`
registers the keyboard and mouse, sends neutral reports and removes both
without capturing input. The host needs permission to open the USB device.

With `[usb-aoa]`, `android-kvm daemon` defaults to `--mode usb`: it never
starts ADB or scrcpy. Unplugging returns focus to the host. AOA is input-only:
it cannot discover rotation or screen size, control power, or forward audio.
Without a USB serial the original scrcpy backend remains the CLI default.

### ADB and clipboard

Select one link. A failed connection returns control to the laptop, never to
another phone or transport. Replace any old `--mode auto` with an explicit mode.

- `--mode wired` (**USB ADB**): use the same data cable and serial as USB AOA.
  Enable **USB debugging**, unlock the phone and accept this laptop's RSA key.
  For an ADB-only setup, use top-level `wired-serial = "YOUR_PHONE_USB_SERIAL"`
  instead of `[usb-aoa]`. No Wi-Fi pairing is needed.
- `--mode wireless` (**Wireless ADB**): enable **Wireless debugging** on
  Android. [Pair in the Omarchy widget](https://github.com/nephilus/omarchy-android-kvm#pair-over-wi-fi)
  or tap **Pair device with pairing code** on the phone and run
  `adb pair IP:PAIR_PORT` on the laptop. Enter the code at the prompt.
  The widget saves the connection address for you. For manual setup, set
  `network-address` to the **connect** address on the main Wireless debugging
  screen, not the pairing port, or use the service name from `adb mdns services`,
  e.g. `adb-SERIAL-random._adb-tls-connect._tcp`. Direct IP connections don't
  need mDNS, but the port can change. When a USB serial is configured the KVM
  checks the phone's identity on each connection.

Install `adb`, `scrcpy` and, on Wayland, `wl-clipboard`. During ADB control,
copy on Android to update the laptop clipboard. **Ctrl+V** on Android sends
the laptop's current plain text and pastes it once. Merely entering the phone
doesn't send anything. Images, files and text exceeding scrcpy's 256 KiB frame
limit aren't shared. Sensitive text may enter either device's clipboard history.
Set `clipboard = false` at the top of the file or turn off **Share clipboard**
in the widget to keep the clipboards separate. No clipboard watcher runs on
the laptop. Audio, if configured, runs only during ADB control in these modes.

### Multiple phones

The widget's **Manage devices** menu saves profiles in
`~/.config/android-kvm/config.toml`. If you edit it by hand, keep it private
with `chmod 600 ~/.config/android-kvm/config.toml`.

For one phone keep the existing configuration. To add several manually,
replace the top-level `network-address`, `wired-serial`, `[usb-aoa]` and any
`scrcpy.serial` with named profiles. Put `device` before the first table. Use short names
(1–18 letters, digits, `_` or `-`) and the USB serial of each phone, not its
Wi-Fi address. `adb devices -l` lists authorized USB devices when plugged in.

```toml
device = "Fold"
android-edge = "bottom"

[devices.Fold]
serial = "PHONE_USB_SERIAL"
network-address = "adb-PHONE-random._adb-tls-connect._tcp"
vendor-id = 0x04e8
width = 2184
height = 1968

[devices.Tablet]
serial = "TABLET_USB_SERIAL"
network-address = "192.168.1.11:37215"
```

Omit `network-address` to disable wireless on that phone. Omit `vendor-id`,
`width` and `height` together for ADB only. Select a name in the widget, or
change `device` and restart the daemon. If the new phone lacks the current
link, the widget switches off. An unknown selection never picks the first phone.

**Forget a laptop:** On that phone open **Wireless debugging → Paired devices**,
tap the laptop and choose **Forget**. For USB, **Revoke USB debugging
authorizations** resets trust for *all* computers on that phone. Stopping KVM,
disconnecting ADB or deleting a profile does not revoke trust. To stop listing
a phone, remove its table and select a remaining name.

### Omarchy bar widget

The [Omarchy widget](https://github.com/nephilus/omarchy-android-kvm) needs
[this fork's release](#install-on-omarchy), not the upstream daemon. Install
Python 3.11 or newer. For wireless discovery, install `avahi`, `python-dbus`
and `python-gobject` and start `avahi-daemon.service`.

**Source builds only:** Point the `android-kvm.service` user service at your
build's `android-kvm daemon`. From the fork checkout, install the drop-in:

```sh
mkdir -p ~/.config/systemd/user/android-kvm.service.d
ln -s "$PWD/omarchy/android-kvm.service.d/omarchy.conf" ~/.config/systemd/user/android-kvm.service.d/
systemctl --user daemon-reload
systemctl --user restart android-kvm.service
```

**All installs:** Install the widget:

```sh
omarchy plugin add https://github.com/nephilus/omarchy-android-kvm.git --enable
```

Run `omarchy plugin update nephilus.android-kvm` to update the widget and
[`android-kvm-update`](#update-the-daemon) to update the release binary.

Click the phone icon to choose **USB AOA** (default), **USB ADB**,
**Wireless ADB** or **Off**. **Off** stops edge capture. Rebuild the daemon
and restart the service when upgrading from the menu with Auto.

To pair over Wi-Fi, enable **Wireless debugging** on the phone. In **Manage
devices → Available devices**, click **Pair** beside the matching IP address.
This opens a code field on the laptop, not a prompt on Android. On the phone,
tap **Pair device with pairing code** and leave that dialog open while you
enter the six digits in the widget. Pairing saves the phone without switching
modes. Click **Connect** under **My devices** to start Wireless ADB. For later
connections, leave Wireless debugging on or turn it back on and click **Connect**.

Under **Phone position**, choose **← Left**, **↑ Above**, **↓ Below** or
**→ Right** (default). For a phone on your left, select **←** and push the
pointer past the laptop's left edge. The widget saves `android-edge` in
`~/.config/android-kvm/config.toml` and highlights the selected arrow.
Changing position briefly restarts an active KVM in the same mode. If KVM is
**Off**, the new position takes effect the next time you turn it on.

Both ADB modes use a separate server with mDNS auto-connect disabled.
Select **USB AOA** or **Off** to stop that server. The widget does not change
Android's debugging settings or stop other ADB servers. If another ADB server
already owns the USB connection, release it before selecting USB ADB.

## Constraints

- One device per daemon. Only the ADB backend requires `adb` and `scrcpy`.
- Key rollover is limited to the six-key boot-style report.
- The control protocol is internal to scrcpy and tied to the installed version.

## License

GPL-3.0-or-later, inherited from the lan-mouse capture crates.

<div align="right">

[![][back-to-top]](#top)

</div>

[back-to-top]: https://img.shields.io/badge/-BACK_TO_TOP-151515?style=flat-square&color=purple
