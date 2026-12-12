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

The Pro 3 case command also uses Python 3, curl, libtatsu and libplist.
The Arch package includes the signing helper. Install its optional runtime
dependencies with `sudo pacman -S --needed python curl libtatsu libplist`.
For the Cargo installation above, install the development files for libtatsu
and libplist, a C compiler, pkg-config and make. From the repository root run:

```sh
make -C tools/firmware/rose PREFIX="$HOME/.local" install
~/.local/bin/calvados firmware check-case-runtime
```

The check uses local files and works with the case disconnected.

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
remain unverified.

**AirPods Pro 2 charging case.** Its firmware is in the same package but is
never offered. A case on firmware before 9.0 can be updated only by an
iPhone or Mac that has the AirPods in Find My; from 9.0 on it can be
reached through the buds, which calvados doesn't do yet. To see the
case's version, plug it into a computer: `lsusb -v -d 05ac:139e | grep
bcdDevice` shows `5a.00` or higher from 9.0 on, `47.xx` to `51.xx` before
(7.1 to 8.1).

**AirPods Pro 3 charging case (A3122).** The separate Linux case updater
accepts a primary reporting A3063, A3064 or A3065. The A3065 relay has been
tested only in software with the original 9B47 archives. If AACP Device
Information (`0x1D`) is missing, the daemon can also read the paired device's
GATT model and firmware revision. It checks the firmware train against the
active primary's own UARP reply before offering the shared earbud image.
If BlueZ lists no GATT services or still hasn't resolved them after
five seconds, the daemon tries [direct Device Information reads](docs/a3122-case-relay.md#identifying-the-primary)
on the same Bluetooth adapter. If identification fails, leave the lid open.
The log shows the primary side, reported model and image separately.
Seeing `model="A3063"` with `package="A3064"` is expected.
Keep the lid open until the log says `case may now be closed`.

In the hardware run, with the earbuds on 9B47, the case reported 8B34
through the primary when the lid closed. The case archive includes a ROSE
payload requiring a case-specific Rap ticket.
`calvados firmware check-case-9b47 ZIP` verifies that archive offline and
reports the requirement. `calvados daemon-rap PAIRED_BT_ADDRESS ZIP` remains a
diagnostic that does not start a transfer.

The live case command sends device-specific signing fields, including
the case ECID and nonce hash, to Apple's signing service. It can also
acknowledge a crash report (`CRSH`), which may let the case discard it.
Keep raw traces and signing data private.

The case updater uses the same D-Bus name as the regular daemon. If your
user service is running, stop it for this session. Substitute the paired
earbud address and the paths to the two original 9B47 archives, case first:

```sh
systemctl --user stop calvados
calvados daemon-case-9b47 PAIRED_BT_ADDRESS CASE_ZIP BUDS_ZIP
```

Fully charge the case and both earbuds. Start with both earbuds seated,
USB-C power connected and the lid open. If the daemon says
`check USB-C power before closing the case`, verify the cable and power source. This
warning uses the last case reading and does not pause the update.
The command keeps the primary earbud connected across lid closure by
offering the A3064 image. It serves at most 10% of its original FTAB
without staging it.
If the session pauses after connecting, the daemon reports what the primary
is waiting for. In particular, battery notifications can arrive before the
AACP Device Information message that identifies the earbud model.
After the lid closes, watch for downstream endpoint 1. In the successful
run, about 15 minutes elapsed between the first case firmware request and
the last stock reply.
Leave the case closed and powered during the transfer and installation.
Calvados checks the active case version, serves the original
A3122 firmware including all of ROSE, reads the case's IM4M challenge and
requests a Rap ticket from Apple's signing service. After the case processes
the ticket and stages the parent asset, the client acknowledges processing
(`0x0F`), sends Apply Staged Assets (`0x0A`) on the same relay and checks the
`0x0B` response. It does not offer 9B47 when the case already reports that
version or newer. The normal earbud updater and Android do not enter this
opt-in path. To cancel before Apply, run `calvados firmware cancel` in
another terminal. A new attempt requires a new invocation. If the link
drops after Apply, check the running case version in a fresh session before
considering another attempt. The earbud version cannot confirm installation
on the case. After the session, exit the foreground daemon with Ctrl-C
and restore the service
with `systemctl --user start calvados` if it was running before.

This firmware path is experimental and provided as is, without warranty.
Installing firmware can leave the case unusable; the person running it accepts
that risk and should verify the case model and both Apple archives first.

On 10 December 2026, the A3122 returned `0x0B status=0, flags=1` for Apply.
After its spontaneous USB disconnect, an independent read-only Bluetooth
session reported active case version **9.1.47.0**, pending version
**0.0.0.0** and last error **0/0**. The primary earbud also reported
**9.1.47.0**. Initial USB re-enumeration failed with `-71`; a cable replug on
the same USB port produced a case chime but no new USB event. On a different
USB port of the same PC, Linux later enumerated the Charging Case HID device
(`05ac:13a1`). The cause of the earlier USB errors is unknown. See the
[A3122 hardware observations and tests](docs/a3122-case-relay.md).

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
- [AppleDB] archived the build records used to locate older Apple packages.
- [apple-compressions] supplied the LZBitmapFast2 decoder used to verify
  the firmware notes on CTAB.
- [Tabler Icons] (MIT): the icons.

[LibrePods]: https://github.com/librepods-org/librepods
[openulla]: https://github.com/mstampfli/openulla
[uarp-dump]: https://github.com/19h/uarp-dump
[ftab-dump]: https://github.com/19h/ftab-dump
[linden/uarp]: https://github.com/linden/uarp
[AppleDB]: https://github.com/littlebyteorg/appledb
[apple-compressions]: https://github.com/retrowave3/apple-compressions
[Tabler Icons]: https://tabler.io/icons

The firmware research: [`docs/firmware.md`](docs/firmware.md).
