# AirPods Pro 3 case relay on Linux

The A3122 charging case and A3064 earbuds have separate 9B47 archives.
An A3063 primary on 8B34 announced downstream endpoint 1 when the lid
closed during an earbud update. That endpoint answered discovery with
status 0 and protocol 5, followed by running firmware 8.1.34. This capture
establishes communication through the primary. It contains no case
firmware offer, acceptance, data pull or installation.

A later CachyOS run used an A3064 left primary already running 9.1.47.0
(UARP v6). With both earbuds docked and the case powered by USB-C, two
ordinary lid closures announced downstream 1 without a firmware offer.
On the second closure the case answered the tag 5 query with 8.1.34.0
(UARP v5). The link dropped after the first closure. Its lifetime during
an actual case transfer remains unmeasured.

## Case archive and personalization

`calvados firmware check-case-9b47 ZIP` verifies the complete A3122 ZIP
against Apple's catalog measurement before opening it. This command works
without a session bus, network or Bluetooth. It exits unsuccessfully if the
case asset needs a ticket that Calvados cannot obtain and deliver.

The 9B47 ROSE payload has metadata 0x88B29100 set to 1, prefix
0x88B29103 set to `Rap`, and measurements for RTKitOS, SoftwareBinaryDsp1
and RTKitIOConfig. The ZIP BuildManifest has AudioAP1 entries. The Rose
request builder in [libtatsu](https://github.com/libimobiledevice/libtatsu/blob/master/src/tss.c)
uses Rap manifest entries and parameters including the device ECID and
nonce. No authenticated A3122 exchange establishing how to obtain these
parameters and deliver the returned ticket has been captured here.

## Offline replay

The protocol crate decodes the discovery result and can build a reply to
an asset-data request from the case. The caller supplies the IDs for the
two UARP sessions and the inner message budget. The reply is limited by
both that budget and the space inside the outer relay. Direct requests
and requests from downstream 2 are ignored. The normal daemon and Android
service have no case-install command.

The optional test takes the unmodified Apple ZIP already on disk. With
the workspace dependencies cached, run:

```sh
A3122_9B47_ZIP=/path/to/A3122-9B47.zip cargo test --offline --locked \
  -p protocol --test a3122_case replay_real_case_archive -- --ignored --nocapture
```

The test pins the full ZIP to the SHA-256 from the [Apple A3122 catalog](https://mesu.apple.com/assets/com_apple_MobileAsset_UARP_A3122/com_apple_MobileAsset_UARP_A3122.xml).
It parses the SuperBinary with Calvados, encodes the offer in memory and
checks the bytes returned for every offset in the advertised binary,
including the short last response and a repeated request. It also checks
endpoint separation, unknown assets and offsets past the end. No Apple
binary is distributed with the test. The synthetic peer requests the
entire binary to exercise offsets; a real accessory selects its own ranges.
The 242-byte inner budget is a Pro 2 reference value used by the fixture.

## Transfer state and remaining hardware work

The in-memory sender compares the complete offer echo, serves range retries,
acknowledges processing for its own asset and records staging only on a
case notification after data has been served. A rejected or interrupted
session cannot resume by replaying the old request. Integrators must discard
the session on timeout, primary switch or link loss. The Linux preflight
and sender both check the archive's ticket requirements before an offer.

The device's response to a firmware offer over v5, its negotiated message
budget, the ROSE ticket exchange and post-install tag 5 remain unverified
on A3122. The Pro 2 protocol-6 rule was established on different hardware.
The Linux daemon has no live case-update command.

See also the [Pro 2 case investigation](case.md).
