<div id="top">
  <div align="center">
    <h1>android-kvm</h1>
    <strong>USB Android software KVM for keyboard and mouse sharing, backed by <a href="https://github.com/Genymobile/scrcpy">scrcpy</a>.</strong>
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
  - [USB without debugging](#usb-without-debugging)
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
| Linux, Wayland | Layer shell or the [input-capture portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.InputCapture.html) | Nix |
| Linux, X11 | X11 | Nix |
| macOS | Native, needs Accessibility and Input Monitoring | Nix, Intel and Apple Silicon |
| Windows | Native | Cargo only |

## Operation

```sh
nix run github:DivitMittal/android-kvm -- check              # dependencies
nix run github:DivitMittal/android-kvm -- daemon --dry-run   # preview, no capture
nix run github:DivitMittal/android-kvm -- daemon
```

The flake exports a package and a [Home Manager](https://github.com/nix-community/home-manager) module. Options are listed in the
[configuration reference](https://github.com/DivitMittal/android-kvm/wiki/Configuration).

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
Without `[usb-aoa]` the original scrcpy backend remains the default.

`--mode auto` tries USB on every swipe, then the configured wireless phone if
USB is unavailable. `--mode wireless` skips USB. Both require `network-address`
(`host:port` or the phone's `._adb-tls-connect._tcp` service name). Enable
Wireless debugging on the phone for these modes. Audio runs only during
scrcpy control when a mode is selected.

### Omarchy bar widget

The [Omarchy widget](https://github.com/nephilus/omarchy-android-kvm) needs
the `feat/usb-aoa-fallback` branch of [this fork](https://github.com/nephilus/android-kvm/tree/feat/usb-aoa-fallback),
not the upstream daemon. The phone position selector requires Python 3.11 or newer.

Configure `[usb-aoa]` and point the `android-kvm.service` user service at this
build's `android-kvm daemon`. From the fork checkout, install the service drop-in:

```sh
mkdir -p ~/.config/systemd/user/android-kvm.service.d
ln -s "$PWD/omarchy/android-kvm.service.d/omarchy.conf" ~/.config/systemd/user/android-kvm.service.d/
systemctl --user daemon-reload
systemctl --user restart android-kvm.service
```

Then install the widget:

```sh
omarchy plugin add https://github.com/nephilus/omarchy-android-kvm.git --enable
```

Run `omarchy plugin update nephilus.android-kvm` to update the widget.
This does not rebuild or restart the Android KVM daemon.

Click the phone icon to choose **USB only**, **Auto (USB first)**,
**Wireless only** or **Off**. Modes do not time out. Starting the service
outside the widget defaults to **USB only**. **Off** stops edge capture.

Under **Phone position**, choose **← Left**, **↑ Above**, **↓ Below** or
**→ Right** (default). For a phone on your left, select **←** and push the
pointer past the laptop's left edge. The widget saves `android-edge` in
`~/.config/android-kvm/config.toml` and highlights the selected arrow.
Changing position briefly restarts an active KVM in the same mode. If KVM is
**Off**, the new position takes effect the next time you turn it on.

Auto and Wireless use a separate ADB server with mDNS auto-connect disabled.
Select **USB only** or **Off** to stop that server. The widget does not change
Android's Wireless debugging switch or stop other ADB servers.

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
