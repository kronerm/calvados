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
- **Linux, experimental: the microphone without the headset profile.** The
  source "AirPods microphone" is there while the laptop has the AirPods
  ("Take over", or play something first); recording from it leaves
  playback at full quality.

## Requirements

| | Minimum | Tested with |
|---|---|---|
| AirPods | AirPods Pro 2 (other AACP AirPods may work) | AirPods Pro 2 (USB-C) |
| Android | 12, with an Xposed framework on libxposed API 101 ([Vector] 2.1+) | 16 and 17 (Pixel 9), Vector 2.2 |
| BlueZ | 5.60 | 5.88 |
| PipeWire | 1.4 | 1.6.12 |
| Noctalia (optional) | 5.4 | 5.8.0 |

What works on which AirPods and hosts, feature by feature, is tracked in
the [compatibility issue]; reports from other setups are welcome there.

AirPods keep a second device connected only if it identifies as an Apple
device: on Android the Xposed module does that, on Linux a line in BlueZ's
config (below). Calvados itself needs no root.

[Vector]: https://github.com/JingMatrix/Vector
[compatibility issue]: https://github.com/kronerm/calvados/issues/8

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
# Optional: connect when the AirPods come out of the case, and show the
# case's battery while the buds are out of it.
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
calvados take                                  # the audio to this computer (the panel's "Take over")
calvados set auto-switch|auto-connect on|off|toggle
calvados set noise anc|transparency|adaptive|next
calvados set cycle anc,transparency,adaptive   # press and hold's modes
calvados set pod <setting> <value>|toggle      # e.g. conversation-awareness on
calvados rename <name>
calvados firmware status|update|cancel|try-probe-case|update-case
```

## Updating the AirPods' firmware

On AirPods Pro 2 (USB-C) and Pro 3 (A3063 or A3064), the panel and the
notification offer **Update** when Apple has newer firmware. On a Pro 3
reporting A3065, only the catalog check is enabled.

1. Charge both buds and the case. Put the buds in the case, plug it in
   and keep the lid open. Your other calvados devices can stay connected.
   Turn off Bluetooth on any iPhone or Mac nearby.
2. Tap **Update** (or `calvados firmware update`). It downloads the
   firmware from Apple and sends it in about 5–8 minutes, until it says
   "Staged: close the lid".
3. Close the lid and leave the case plugged in for about 30 minutes: the
   case installs it on both buds.
4. Open the lid; the new version shows once they're connected.

If it fails, the line says why; close and reopen the case and try again.
The AirPods talk updates with one device at a time: calvados leaves that
alone while another device is connected, but an Apple device may not. If
they don't answer, disconnect it and retry. Your other calvados device
shows the progress meanwhile.

**How safe is it?** The AirPods only accept Apple-signed firmware newer
than what they run, and install it themselves, as they do from an iPhone.
It was done from Linux on Pro 2 (9.0.348 to 9.1.47) and Pro 3 (8.1.34
to 9.1.47). The phone runs the same code.
Still, if an update goes wrong, only Apple can fix it.

**The case is separate.** On Pro 2, its firmware is in the buds'
package. Calvados can read the case's version through the buds from
9.0 on. An older Pro 2 case can be updated only by an iPhone or Mac
that has the AirPods in Find My. To see the
case's version, plug it into a computer: `lsusb -v -d 05ac:139e | grep
bcdDevice` shows `5a.00` or higher from 9.0 on, `47.xx` to `51.xx` before
(7.1 to 8.1).

### Pro 3 charging case (A3122, Linux, experimental)

Check the [case model](https://support.apple.com/en-us/109525) yourself.
The relay may report just "AirPods Charging Case". This needs A3063 or
A3064 buds already on the latest release and a newer A3122 package for
that same build. The case asks for a ticket. To get it, calvados sends
the case identifier (ECID), nonce hash and firmware measurements to
Apple, which sees your IP address. Acknowledging a diagnostic report
may also clear it on the case.

1. Charge both buds and the case. Disconnect other hosts, put both buds
   inside, plug the case into USB-C and keep the lid open.
2. Run `calvados firmware update-case`. Type `A3122` to confirm the
   model and agree to the request. Close the lid **when prompted**.
   Leave it closed and plugged in. Quitting the command leaves the daemon
   running. Check progress with `calvados firmware status` or use
   `calvados firmware cancel` to stop before Apply.
3. If the case accepts Apply, give it 30 minutes. Reopen it and check
   the running version with `calvados firmware try-probe-case` and the
   [logs](#logs). Check it before retrying if the connection dropped.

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
- [pods] (MIT): the microphone over AACP and its AAC-ELD decoder, which
  calvados builds in.
- [uarp-dump], [ftab-dump], [linden/uarp]: the firmware's container formats.
- [libtatsu]: the fields in the Rose signing request.
- [Tabler Icons] (MIT): the icons.

[LibrePods]: https://github.com/librepods-org/librepods
[openulla]: https://github.com/mstampfli/openulla
[pods]: https://github.com/superultrainc/pods
[uarp-dump]: https://github.com/19h/uarp-dump
[ftab-dump]: https://github.com/19h/ftab-dump
[linden/uarp]: https://github.com/linden/uarp
[libtatsu]: https://github.com/libimobiledevice/libtatsu
[Tabler Icons]: https://tabler.io/icons

The firmware research: [`docs/firmware.md`](docs/firmware.md).
