# Calvados

AirPods Pro 2 on Android and Linux the way they work across Apple devices:
the audio follows whichever device starts playing, the AirPods connect when
they come out of the case, and their battery, noise control and settings
are a tap away.

<p align="center">
  <img src="docs/screenshots/android-expanded.png" height="360" alt="The Android notification, expanded">
  <img src="docs/screenshots/noctalia-panel.png" height="360" alt="The Noctalia panel on Linux">
</p>

## What it does

- **Automatic switching:** starting media or a call on one device takes the
  AirPods from the other, which pauses.
- **Automatic connection:** the AirPods connect when they come out of the
  case nearby, and again if they drop while you wear them.
- **Ear detection:** taking a bud out pauses, putting it back resumes.
  Putting a bud in while something plays takes the AirPods; with both in
  the case, playing stays on the device's own speakers.
- **Status and controls:** battery, where each bud is and noise control,
  in the phone's notification and a Linux status bar panel.
- **The AirPods' settings:** Conversation Awareness, Personalized Volume,
  the stem's press and swipe behavior, the name and more.
- **Firmware updates** for the buds, from Apple's own catalog.

## Requirements

| | Minimum | Tested with |
|---|---|---|
| AirPods | AirPods Pro 2 (other AACP AirPods may work) | AirPods Pro 2 (USB-C), plus [earbud firmware updates](#updating-the-airpods-firmware) on Pro 3 |
| Android | 12, with an Xposed framework on libxposed API 101 ([Vector] 2.1+) | 16 and 17 (Pixel 9) |
| BlueZ | 5.60 | 5.87 |
| PipeWire | 0.3 | 1.6.8 |
| Noctalia (optional) | 5.4 | 5.4.1 |

AirPods keep a second device connected only if it identifies as an Apple
device: on Android the Xposed module does that, on Linux a line in BlueZ's
config (below). Calvados itself needs no root.

[Vector]: https://github.com/JingMatrix/Vector

## Getting it

The [releases](https://github.com/kronerm/calvados/releases) have the
signed Android app (also the Xposed module) and an Arch Linux package.
"testing" is the latest build from main, newer than the last release. Or
build them yourself (below).

## Android

1. Install the app (from a release, or built below). It is also the Xposed
   module; uninstall the separate one older releases had
   (`dev.kroner.calvados.xposed`).
2. Enable Calvados in Vector, then turn Bluetooth off and on. Again after
   updating.
3. Open Calvados once and grant the permissions. It has no window, only a
   notification.

The notification shows the AirPods' status and battery:

<p align="center">
  <img src="docs/screenshots/android-collapsed.png" width="420" alt="The collapsed notification">
</p>

Expanded, it has the noise control, Conversation Awareness and
Personalized Volume. The dot in a noise tile's corner picks the modes that
pressing and holding a stem cycles through. **More** has the rest:

<p align="center">
  <img src="docs/screenshots/android-more.png" width="420" alt="The notification's More page">
</p>

- **Automatic switching:** media or an answered call on the phone takes the
  AirPods (unless the other device is on a call).
- **Automatic connection:** connect when the AirPods come out of the case
  nearby, even if another device had them last.
- **AirPods:** the settings the AirPods keep themselves, the same on every
  device, and **Rename**.

The app checks Apple's catalog for new AirPods firmware once a day, its
only use of the network. On LineageOS, allow it network access (Settings →
Apps → Calvados → Mobile data & Wi-Fi).

**Building the APKs** needs Rust, the Android SDK and NDK (`ANDROID_HOME`,
and `ANDROID_NDK_ROOT` unless it's at `/opt/android-ndk`), a JDK,
[cargo-apk2](https://crates.io/crates/cargo-apk2) (`cargo install
cargo-apk2`) and the SDK's `d8`, `zipalign` and `apksigner` on `PATH`:

```sh
cargo app-build      # -> target/debug/apk/calvados.apk
cargo app-run        # or: build, install and start it
```

## Linux

**1. Configure BlueZ.** Add to `/etc/bluetooth/main.conf` under
`[General]`, then `sudo systemctl restart bluetooth`:

```ini
# Required: identify as an Apple device.
DeviceID = bluetooth:004C:0000:0000
# Optional: connect when the AirPods come out of the case.
Experimental = true
```

**2. Install and start the daemon.** On Arch Linux, the release's package
(`sudo pacman -U calvados-*.pkg.tar.zst`) or a checkout (`makepkg -si`),
then:

```sh
systemctl --user enable --now calvados
```

Elsewhere, with Rust:

```sh
cargo install --path crates/linux --root ~/.local
sudo setcap cap_net_raw+ep ~/.local/bin/calvados      # optional: traffic logging
mkdir -p ~/.config/systemd/user
cp crates/linux/dist/calvados.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now calvados
```

After an update, install again and `systemctl --user restart calvados`.

The laptop stays connected but silent while the phone has the audio, and
takes it when an MPRIS player starts playing audio on it. A player that
only remote-controls another device (Spotify Connect and the like) doesn't
count.

### Noctalia

A bar widget and a panel with the same controls as the phone. Link the
plugin, enable it, and add the widget `kroner/calvados:bar` to the bar:

```sh
mkdir -p ~/.local/share/noctalia/plugins
ln -s /usr/share/calvados/noctalia ~/.local/share/noctalia/plugins/calvados
noctalia msg plugins enable kroner/calvados
```

<p align="center">
  <img src="docs/screenshots/noctalia-more.png" width="360" alt="The panel's More section">
</p>

### Command line

For scripts and other bars; the same is on D-Bus as `dev.kroner.Calvados`.

```sh
calvados watch                                 # the state as JSON, a line per change
calvados set auto-switch|auto-connect on|off|toggle
calvados set noise anc|transparency|adaptive|next
calvados set cycle anc,transparency,adaptive   # press and hold's modes
calvados set pod <setting> <value>|toggle      # e.g. conversation-awareness on
calvados rename <name>
calvados firmware status|update|cancel
```

## Updating the AirPods' firmware

When Apple has newer firmware, the panel and the notification say so and
offer **Update**.
Calvados reads the image named in Apple's ZIP and checks the earbud firmware
table against its embedded SHA-256 digest before offering it.

1. Fully charge both buds and the case before starting. Keep both buds
   in the open case and leave it plugged in. The buds can show “charging”
   even with the cable unplugged. Other Calvados devices can stay connected.
   Turn off Bluetooth on any nearby iPhone or Mac.
2. Tap **Update** (or `calvados firmware update`). It downloads the
   firmware from Apple and transfers it over Bluetooth. Wait for
   "Staged: close the lid". The Pro 3 transfer from 8B34 to 9B47 took
   6 min 10 s in one Linux run.
3. Close the lid and leave the case plugged in for about 30 minutes: the
   case installs it on both buds.
4. Open the lid and reconnect. If the display still says "Staged" and two
   hosts are connected, disconnect the other host briefly. Calvados can
   then read the running version from the earbuds. While either host
   reports a staged update, leave the case to finish installing it.
   If the old version still appears, reconnect after charging with the lid
   closed. Calvados checks once per settled connection. `cancel` can withdraw
   an active transfer but cannot undo staging.

If the transfer fails before staging, check the reported reason. The
AirPods talk to one updater at a time. If they stop answering, disconnect
other hosts, close and reopen the case, then retry. A second Calvados
device can follow the progress.

The percentage estimates how far through the firmware table the earbuds
have read. Requesting the same block again leaves the estimate unchanged.
After a reconnect it can drop if the earbuds restart at an earlier block.
Wait for “Staged” even if the display already reads 100%.

**How safe is it?** Calvados checks for a newer earbud release before
offering it. The AirPods verify and install the firmware themselves.
Linux updates have been verified on AirPods Pro 2 (USB-C) from 9A348 to
9B47 and on AirPods Pro 3 (A3063 primary) from 8B34 to 9B47. The Android
app uses the same update engine. See the [hardware results](docs/uarp.md#observed-on-real-pods).
A failed update may leave the device unusable and require service.

**AirPods Pro 3 earbuds.** Calvados looks up firmware in Apple's A3064
catalog when the primary reports A3063, A3064 or A3065. For A3065, only
the catalog lookup and package validation have been tested, offline with
the original 9B47 archive. A transfer and installation on A3065 hardware
remain unverified. The A3122 charging case has a separate package.

**The case isn't updated.** On AirPods Pro 2 (USB-C), the earbud package
also contains case firmware.
Calvados offers the earbud image only. A case on firmware before 9.0 can
be updated only by an iPhone or Mac that has the AirPods in Find My. From
9.0 on it can be reached through the buds, which calvados doesn't do yet. To see the
case's version, plug it into a computer: `lsusb -v -d 05ac:139e | grep
bcdDevice` shows `5a.00` or higher from 9.0 on, `47.xx` to `51.xx` before
(7.1 to 8.1).

## Logs

- **Android:** logcat, and daily files in the app's storage (root needed):
  `adb shell "su -c 'cat /data/data/dev.kroner.calvados/files/logs/calvados.$(date -u +%F).log'"`.
- **Linux:** `journalctl --user -u calvados -f`.

## Known issues

- **Switching back and forth quickly**, or pausing and playing right
  after a switch, occasionally reboots the AirPods; updating from 7.1.21
  to 9.0.348 didn't fix it. Both devices reconnect by themselves.
- **A switch to the laptop can stall** for a few seconds; the laptop
  restarts its stream.
- **Putting the primary bud in the case** drops the link for a few seconds.
- **Linux: a player whose MPRIS interface runs in another program** than
  its audio (mpd with mpDris2) doesn't take the AirPods when it starts.

## Credits

- [LibrePods]: most of what's known about the AirPods protocol, the BLE
  advertisement, and the Android approach (both Bluetooth stack hooks).
- [openulla]: the firmware's AAP framing and command table.
- [uarp-dump], [ftab-dump], [linden/uarp]: the firmware's container formats.
- [Tabler Icons] (MIT): the icons.

[LibrePods]: https://github.com/librepods-org/librepods
[openulla]: https://github.com/mstampfli/openulla
[uarp-dump]: https://github.com/19h/uarp-dump
[ftab-dump]: https://github.com/19h/ftab-dump
[linden/uarp]: https://github.com/linden/uarp
[Tabler Icons]: https://tabler.io/icons

The firmware research: [`docs/firmware.md`](docs/firmware.md).
