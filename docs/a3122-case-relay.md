# AirPods Pro 3 case relay on Linux

The A3122 charging case and A3064 earbuds have separate 9B47 archives.
An A3063 primary on 8B34 announced downstream endpoint 1 when the lid
closed during an earbud update. That endpoint answered discovery with
status 0 and protocol 5, followed by running firmware 8.1.34. This capture
establishes communication through the primary. It contains no case
firmware offer, acceptance, data pull or installation.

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

## What a live updater still needs

- Bind the case session to the intended accessory, the current primary
  and a freshly verified A3122 catalog entry. A build label or an
  `AirPods3,4` manifest also matches the earbud package.
- Establish how a case-only session is opened and kept available when the
  buds already run 9B47. Determine which operations the A3122 accepts at
  the negotiated version and what inner message size it supports. The
  protocol-6 offer rule documented for Pro 2 does not settle the question
  for this model.
- Drive offer acceptance, rejection, timeouts, teardown on endpoint loss
  or a primary change, and independent message sequences for both sessions.
  The case archive includes BAPP, NERF, STFW and ROSE alongside FTAB.
  The earbud updater measures progress against FTAB alone. The payloads
  the case selects, and any Apple authorization or personalization it
  requires, are unverified. A catalog hash is an integrity check only.
- Track the case's own processing result and verify its running version
  after installation. An earbud staging acknowledgement or a successful
  replay cannot establish either result.

See also the [Pro 2 case investigation](case.md) for the corresponding
observations on that hardware.
