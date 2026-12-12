# AirPods Pro 3 case relay on Linux

The A3122 charging case and A3064 earbuds have separate 9B47 archives.
On 10 December 2026 a case running 8B34 installed 9B47 via an A3064
primary on CachyOS. A new connection confirmed case tag 5 `9.1.47.0`.
See [how to run the Linux command](#linux-session-diagnostic) and the
[hardware observations](#hardware-observations) for the individual attempts.

## Finding the case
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
without a session bus, network or Bluetooth. It reports when the archive
requires a Rap ticket; obtaining and delivering one needs a live case challenge.

The 9B47 ROSE payload has metadata 0x88B29100 set to 1, prefix
0x88B29103 set to `Rap`, and measurements for RTKitOS, SoftwareBinaryDsp1
and RTKitIOConfig. The ZIP BuildManifest has AudioAP1 entries. The Rose
request builder in [libtatsu](https://github.com/libimobiledevice/libtatsu/blob/master/src/tss.c)
uses Rap manifest entries and parameters including the device ECID and
nonce. A later live session received an IM4M challenge after serving the
complete original ROSE payload. Its asset metadata contained only the
firmware parent ID; its payload metadata contained `ROSE`, `Rap`, the case's
ECID and nonces, and three SHA-384 measurements matching the stock 9B47
components. These private values are not included here. The
[offline signer tools](../tools/firmware/rose/README.md#prepare-a-rap-request-and-inspect-a-saved-response)
prepare the host request from a decoded parameter plist and read a saved
TSS reply. The stock-archive preflight reports that an ordinary, unsigned
case transfer cannot proceed without a ticket; the explicitly selected Rap
path is intended to handle that requirement during one live case session.

## Offline replay

The protocol crate decodes the discovery result and can build a reply to
an asset-data request from the case. The caller supplies the IDs for the
two UARP sessions and the inner message budget. The reply is limited by
both that budget and the space inside the outer relay. Direct requests
and requests from downstream 2 are ignored. The normal updater and Android
service have no case-install command; the Linux command below is opt-in.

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

## Transfer state and case-originated assets

The in-memory sender compares the complete offer echo, serves range retries,
acknowledges processing for its own asset and records staging only on a
case notification after data has been served. A rejected or interrupted
session cannot resume by replaying the old request. Integrators must discard
the session on timeout, primary switch or link loss. The Linux preflight
and ordinary sender check the archive's ticket requirements before an offer.
The Rap sender serves the complete original ROSE payload, while parent
staging remains gated on confirmation of the ticket in the same session.

### Auxiliary case assets

The case can offer an `MTIC` metrics index or `CRSH` crash report separately
from an IM4M challenge. The opt-in sender echoes a supported descriptor,
then reads at most 16 KiB in correlated ranges. It checks each response's
asset ID, offset, status and byte counts; `MTIC` must also have a valid
SuperBinary envelope. After the complete body, the sender discards its bytes,
sends a success receipt (`0x09`) and requires the exact receipt confirmation
(`0x0f`). `CRSH` contents are opaque; acknowledging receipt may let the case
release the report, so this path does not promise to preserve it. Firmware
transfer can continue after that exchange. One live run progressed after
`CRSH` receipt, but whether that receipt was necessary remains unproven.

### Case-originated IM4M offers

A case can act as the source of a dynamic asset during the same session in
which the host serves firmware. The two directions have their own asset IDs.
For a single-payload dynamic descriptor tagged `IM4M`, the case receiver
returns an Asset Available acknowledgement (0x0d) that echoes all 30
descriptor bytes. It retains the descriptor independently of firmware
progress. An identical offer is acknowledged again. A different offer
cannot replace the pending one until withdrawal or the end of the session.

The protocol tests exercise this exchange before ROSE and after the full
896,868-byte ROSE payload from the pinned 9B47 case ZIP. Both schedules
and the incoming offer are synthetic. The Linux and Android engines only
report the ID and length of a tagged case offer outside the opt-in case transfer.
The per-session Rust receiver can pull one bounded range at a time from
an explicitly tagged case offer. It continues at the actual byte count
returned, discards partial data on withdrawal or link reset, and delivers
the complete body once. An untagged descriptor alone leaves the payload
type unknown. The [IM4M body replay](../tools/firmware/rose/README.md#replay-a-case-originated-im4m-body)
covers decoding a supported request and reconstructing the controller's reply
in memory. The case offered a complete IM4M body after all ROSE bytes in a
live session; the synthetic tests also cover an earlier offer. The later
successful hardware session is described below. An offline replay alone does
not establish ticket acceptance.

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
query, then the link closed before a correlated values message. Those bulk
queries did not reveal the device-specific signing inputs; the later IM4M
challenge did. The observed
accessory-originated dynamic offer carried the descriptor tag `MTIC`.
A descriptor tag and a payload tag inside an asset are separate fields.
These observations predate the opt-in live case-update command.

In an explicit 9B47 session on 10 December 2026, the case again accepted
the stock offer. Calvados answered its first 206-byte ROSE request with
the original bytes at 15,758,161. The next request was for another 206
bytes at 15,758,367, still inside `rkos`; the case had not offered IM4M.
The diagnostic gate withheld that request and withdrew the offer after
60 seconds. The 206-byte limit is a test boundary, not a boundary in the
Apple archive. ROSE data spans 15,758,161..16,655,029 (896,868 bytes).
No case installation was confirmed by this session.

In a subsequent opt-in session, the A3122 requested the full original ROSE
payload and then offered a 704-byte IM4M body. The signing worker rejected
that body because its parser expected the challenge fields in the asset
metadata instead of the payload metadata; it sent no Apple signing request
and returned no ticket. The USB device disconnected and reappeared about
five seconds after the session ended. That timing is consistent with a case
restart, but does not establish its cause. The last independently verified
active case version was 8.1.34.0; this run did not confirm staging or an
installed update. The corrected parser accepts the captured metadata layout
in offline replay.

In the next opt-in session, the case offered `MTIC`. The host echoed the
descriptor but did not read the body. The A3122 accepted the stock 9B47 offer
and sent no firmware DataRequest for 60 seconds. A subsequent read still
reported active version 8.1.34.0. This observation motivated the bounded
auxiliary read path above; it does not prove that `MTIC` caused the stall.

In the following opt-in session, the host read a complete 8,308-byte `CRSH`
body and exchanged the success receipt (`0x09`) and exact confirmation
(`0x0f`). The case then requested stock firmware ranges. Calvados served the
first 206 ROSE bytes and later the complete original ROSE payload; the case
offered a complete IM4M challenge after ROSE. Apple's signing service returned
`STATUS=0`, `MESSAGE=SUCCESS` and a 2,550-byte `Rap,Ticket`. The then-current
response parser rejected the envelope's `@ServerVersion` and `@ServerConfig`
keys, so no ticket asset was offered to the case and no staging was confirmed.
The USB device disconnected and reappeared about five seconds after the
session aborted. The corrected parser accepts that saved response and
reconstructs a 3,254-byte IM4M reply in offline replay. Ticket delivery,
case acceptance and installation were not verified in that run.

A later session with the corrected response parser delivered the 3,254-byte
reply, which the case requested in full. The case reported successful
processing of the Rap asset and then staged the parent 9B47 asset. That
client version did not send Apply Staged Assets. A fresh read still reported
active version 8.1.34.0, including after a manual USB power cycle. This
separated successful staging from installation.

In the final 10 December session, the A3122 again requested the original
ROSE payload and offered IM4M afterward. Apple returned a Rap ticket for
the challenge; the case consumed the reply, confirmed its processing and
reported the parent asset staged. Calvados acknowledged that notification
with `0x0F`, then sent Apply Staged Assets (`0x0A`) on the same relay. The
case's `0x0B` response contained status 0 and flags 1, the UARP success
value. About 52 seconds later, USB disconnected without operator action;
initial re-enumeration attempts failed with `-71`. After 30 minutes with the
lid closed, a separate read-only Bluetooth session returned primary earbud
version 9.1.47.0 and case tag 5 **active version 9.1.47.0**, tag 6
**0.0.0.0** and tag 8 **error 0/0**. This readback confirms that the A3122
installed 9B47. It does not by itself establish the state of the USB data
interface after the reboot. On a later cable replug with the lid open, the
case chimed, but the host still saw neither a `05ac:13a1` USB device nor a
new kernel USB event on that port. On a different USB port of the same PC,
Linux later enumerated the Charging Case HID device (`05ac:13a1`), which
remained visible after one more disconnect and successful reconnection.
Its USB `bcdDevice` field changed from `51.09` before the update to `5b.00`
afterward; this supports the readback without encoding the UARP version
exactly. The cause of the initial `-71` errors and failed enumeration on
the first port is unknown; these observations do not establish intentional
firmware behavior. No private ECID, nonce or ticket is included in this
report.

## Linux session diagnostic

The case update mode is experimental and provided as is, without warranty.
A failed firmware installation can leave the case unusable. The operator
accepts that risk and should verify the case model and both original Apple
archives before starting.

Run `calvados firmware check-case-runtime` after installing the case tools.
It checks the signing worker, its authenticated connection to the installed
controller, the CA file, curl and the native builder without opening BlueZ
or contacting Apple. Both case commands perform this check at startup.
The [Linux installation instructions](../README.md#linux) cover the Arch
package and a user prefix. Stop the regular Calvados user service before
starting either foreground daemon. Restart it after the session.

The opt-in `calvados daemon-rap PAIRED_BT_ADDRESS ZIP` mode uses one selected,
paired Bluetooth connection. It asks downstream endpoint 1 for information
tag 2 but does not initiate a case transfer. A link loss or primary-bud
switch ends the diagnostic session.

The separate `calvados daemon-case-9b47 PAIRED_BT_ADDRESS CASE_ZIP BUDS_ZIP`
mode uses the same paired peer. Once the Pro 3 primary accepts its hold,
the controller queries the case model and active version on that route.
An incompatible model rules out an offer in either response order. If the
model query goes unanswered for two seconds, the case can proceed on the
selected route using its active version. A later contradictory model reply
stops the transfer.

Calvados verifies both original Apple 9B47 ZIPs, one for A3122 and one for
A3064. It first offers the A3064 image to the primary earbud with an
advertised version bump. It serves at most 10% of the original FTAB to keep
the Bluetooth link open across lid closure. Calvados never stages this
temporary offer and retires it after about 30 minutes. Start with both
earbuds seated, USB-C power connected and the lid open. When Calvados
reports that the earbud hold is ready, close the lid.

### Identifying the primary

The AACP role report (`0x08`) identifies the active side. The primary
normally also supplies its model in Device Information (`0x1D`). If that
message is missing, the case update command reads Model Number (`2A24`)
and Firmware Revision (`2A26`) from the paired BlueZ device's primary
Device Information Service (`180A`). It calls `ReadValue` on both
characteristics. A3063, A3064 and A3065 all use the A3064 earbud image.

The hold log records `side` from the role report, `model` from the indicated
`source`, and `package` for the shared A3064 image. In one session the side
read Left while the model field read A3063. Fresh connections reported
A3064 on the left and A3063 on the right. The timing of the earlier
identity report is unknown. Do not infer the primary from the ZIP name.

GATT identifies the paired product. To check the active primary separately,
the daemon asks it for UARP information tag 5 on AACP. Its major and minor
version must match the packed GATT revision. A fresh AACP firmware string,
when present, must also agree with the full GATT revision. A downstream
case reply, a cached firmware version or a missing characteristic cannot
authorize an offer. The log identifies the successful fallback as
`GATT DIS + primary UARP`. A role change or reconnect requires new evidence.

On my Pro 3 pair, BlueZ sometimes reported an empty GATT service list.
On another connection, `ServicesResolved` stayed false for 30 seconds
while direct reads worked. The daemon tries BR/EDR ATT on the AACP
adapter if the list is empty or resolution is still pending after five
seconds. It checks the pairing and connection again. A BlueZ error or
a nonempty list with incomplete or ambiguous DIS data stops the lookup.

The reader uses [Find By Type Value and Read By Type](https://www.bluetooth.com/wp-content/uploads/Files/Specification/HTML/Core_v7.0/out/en/host/attributeprotocol-att--specification.html)
to locate one primary DIS and read both values within its handle range.
It checks the rest of each range for duplicates. On 9B47 a search for
another Model Number from `0048` through `004E` returned `01 08 4E 00 0A`
(Attribute Not Found at the last handle). For Read By Type only, the
reader accepts either boundary of the requested range in that error.
A second result still fails discovery.

I tested the reader on a single pair with A3063 and A3064 as primary
in separate sessions. A read-only client ignored `0x1D` for selection
and checked it independently. Both primaries and the case through each
one reported UARP 6, active `9.1.47.0` and pending `0.0.0.0`. I made no
firmware offer in these sessions. Both buds actually sent `0x1D`.
The full update path without that message and the A3065 route remain
offline tests. A virtual A3065 on 8B41 and an A3122 on 8A357 reached
the case offer with the two original 9B47 archives.

### Case transfer

A conflicting model before the offer releases the primary hold and
disarms this invocation. An unanswered model query follows the two-second
rule above. Check the physical case model before running the command.

Once the route is eligible and the active version is older, the host offers
the unmodified Apple A3122 9B47 image through the primary earbud. It serves requested
stock case bytes, including all of ROSE. If the case offers an IM4M challenge,
Calvados reads it and builds an Apple Rap request from the case's ECID,
challenge fields and the package's measured ROSE components. If Apple returns
a usable ticket, the controller offers it as a new dynamic IM4M asset and
waits for the case's processing result before accepting parent
staging. A refusal by Apple ends the signing attempt. If Apple issues
a ticket and the case rejects it, Calvados acknowledges that rejection,
withdraws the parent and releases the hold. It logs the case flags separately.

On success it acknowledges parent processing (`0x0F`), then sends one Apply
Staged Assets request (`0x0A`) on the same relay. Only a successful write
of that request starts the 30-second wait for `0x0B`. A response in the
same incoming batch as the staged notification is too early. Status 0
with flags 1 reports success. Read the running version in a new session
to verify installation. If the relay drops before the response, the
Apply result is unknown and the command does not retry blindly. A case
already reporting 9B47 or newer receives no stock offer. An explicit
`calvados firmware cancel` disarms this invocation across reconnects,
including while the controller is still waiting for the case. USB-C supplies
power; UARP uses Bluetooth through the earbud. This mode is isolated from the
normal earbud update and Android.

The case can echo the complete offer descriptor (`0x0D`) and immediately
deny it in a processing notification (`0x09`), before asking for any
firmware. One A3122 session returned flags `0x0202` at that point. UARP
defines these as upload denied with reason “priority activity.” The
capture does not identify that activity. The signing service was never
contacted in that session. An Apply reply and a fresh running-version
read are separate, later observations.

The full signing and reply path has been exercised offline with a captured
challenge and a simulated signing response. The isolated test uses the real
Rust demultiplexer, private worker connection, libtatsu builder and Rust
response parser with a loopback TLS signing fixture. It covers IM4M before
ROSE and after the complete original payload, request-without-response,
missing echo, signing refusal and disconnection while a response is pending.
A successful offline response means TSS returned a `Rap,Ticket` field; that
test alone does not establish hardware acceptance. The live session above
confirmed ticket delivery, parent staging, Apply success and active version
9.1.47.0 in a separate readback.

See the [offline ROSE diagnostics](../tools/firmware/rose/README.md) for a
transport-independent replay and comparison of the two Apple packages,
and the [Pro 2 case investigation](case.md) for earlier hardware.
