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
(UARP v5). The link dropped after the first closure. Later tests on this setup are described below.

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
parameters and deliver the returned ticket has been captured here. The
[offline signer tools](../tools/firmware/rose/README.md#prepare-a-rap-request-and-inspect-a-saved-response)
prepare the host request from a decoded parameter plist and read a saved
TSS reply. The stock-archive preflight still reports the live exchange as
unavailable.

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

### Case-originated IM4M offers

A case can act as the source of a dynamic asset during the same session in
which the host serves firmware. The two directions have their own asset IDs.
For a single-payload dynamic descriptor tagged `IM4M`, the case receiver
returns an Asset Available acknowledgement (0x0d) that echoes all 30
descriptor bytes. It retains the descriptor independently of firmware
progress. An identical offer is acknowledged again. A different offer
cannot replace the pending one until withdrawal or the end of the session.

The protocol tests exercise this exchange on either side of a 206-byte ROSE
response. The optional Apple-archive replay above checks the same two orders
using the first 206 ROSE bytes from the pinned 9B47 case ZIP. Both schedules
and the incoming offer are synthetic. The Linux and Android engines only
report the ID and length of a tagged case offer outside a case transfer.
The per-session Rust receiver can pull one bounded range at a time from
an explicitly tagged case offer. It continues at the actual byte count
returned, discards partial data on withdrawal or link reset, and delivers
the complete body once. An untagged descriptor alone leaves the payload
type unknown. The [IM4M body replay](../tools/firmware/rose/README.md#replay-a-case-originated-im4m-body)
covers decoding a supported request and reconstructing the controller's reply
in memory. The actual request layout, ticket binding and order relative to
the first ROSE response remain unverified on A3122 hardware.

### Hardware observations

A later experimental host offered the original 9B47 descriptor over protocol
5. The A3122 echoed the offer and pulled 102,464 bytes of BAPP and 402,712
bytes of NERF. After requesting ROSE metadata it requested 206 bytes at
SuperBinary offset 15,758,161, the start of the ROSE data. Its first 48
bytes are the table header, the next 80 the directory, and the remaining
78 belong to `rkos`. The host withdrew the offer at that point. This run
did not establish how the case requests personalization. The subsequent
case query reported active 8.1.34.0, staged 0.0.0.0 and last error 0/0.

In two short read-only sessions the case acknowledged a bulk information
query in the ROSE context. The manufacturer query timed out after 12 s.
The chip-model query received a status-zero echo matching the complete
query, then the link closed before a correlated values message. The
model and device-specific signing inputs remain unknown. The observed
accessory-originated dynamic offer carried the descriptor tag `MTIC`.
A descriptor tag and a payload tag inside an asset are separate fields.
The Linux daemon has no live case-update command.

## Linux session diagnostic

The opt-in `calvados daemon-rap PAIRED_BT_ADDRESS ZIP` mode uses one selected,
paired Bluetooth connection. It asks downstream endpoint 1 for information
tag 2 and requires the model `A3122` before following a stock 9B47 offer.
Only a descriptor sent by that daemon and echoed by the case establishes the
parent asset. The case's IM4M offer and each requested and successfully sent
206-byte ROSE prefix are recorded in order without logging their contents.
The worker receives only frames from that session. A link loss, primary-bud
switch, asset withdrawal or timeout ends it.

The normal Calvados updater does not offer the A3122 package through this
route or retrieve a case-originated IM4M body. Thus this mode can check the
model on a real link, while the full signing path has only been exercised
with simulated UARP messages. The isolated test uses the real Rust demultiplexer,
private worker connection, libtatsu builder and Rust response parser with a
loopback TLS signing fixture. It covers IM4M before and after the stock 206
bytes, request-without-response, missing echo, wrong model, signing refusal
and disconnection while a response is pending. A successful response means
that TSS returned a `Rap,Ticket` field. The accessory's acceptance and the
actual order on A3122 hardware remain unverified.

See the [offline ROSE diagnostics](../tools/firmware/rose/README.md) for a
transport-independent replay and comparison of the two Apple packages,
and the [Pro 2 case investigation](case.md) for earlier hardware.
