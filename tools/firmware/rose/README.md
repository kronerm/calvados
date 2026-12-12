# ROSE diagnostics for 9B47

This directory contains offline tests for the A3122 charging case and the
A3064 earbud catalog. Calvados can display metadata from its own Linux UARP
session. The replay uses the same decoder and runs before D-Bus initialization.

## Reproduce the offline verification

Run from the repository root with cached Cargo dependencies, Python 3.11+
(for the test fixtures), a C compiler, pkg-config, libtatsu and libplist
development files, the openssl CLI and /usr/bin/curl with HTTPS support.

```sh
tools/firmware/rose/run-offline.sh /path/to/A3122-9B47.zip /path/to/A3064-9B47.zip
```

The runner pins both compressed archives by size and SHA-256, checks their
three measured ROSE entries against their table contents, exercises the
native libtatsu Rose builder for each model, runs the Rust workspace tests,
and replays the case archive in memory through the range server. The Rust
fixture checks a synthetic `IM4M` offer before ROSE and after all 896,868
original ROSE bytes, including the second 206-byte request observed on the
case, and checks the client's replies. It also replays a historical case
descriptor and a synthetic withdrawal at the first ROSE request, as in
the early diagnostic. Later live runs served the full payload. The suite
includes the extractor tests for repeated telemetry maps.

The offline `progress.py` reader matches each reply to a pending offset
and requested length. It tracks up to 256 outstanding reads, including
retries, and discards them on a stock or wildcard withdrawal. This limit
bounds memory when a trace is incomplete. It is local to the reader.

An additional synthetic test
reassembles a device-originated request for the case and both earbud routes,
checks all three stock digests, and rejects incomplete traces. The runner accepts local ZIPs
and has no download step. The native builder writes its request to a local
pipe and calls no TSS transport. The signer replay also uses a synthetic identity, exercises success and denial,
and checks that the exported request stays private. The runner removes its
temporary files on exit.

## Prepare a Rap request and inspect a saved response

For an installed controller, follow the [case helper installation
instructions](../../../README.md#linux). The local preflight is
`calvados firmware check-case-runtime`. The examples below use a separate
builder in the working directory for offline analysis.

To test a packaged installation, run `tools/firmware/rose/check_installed_runtime.sh PREFIX`
from the repository root. Supply the directory containing `bin/calvados`
and `lib/calvados/rap`. On Linux with unprivileged user namespaces, the
test copies those files into a private mount and checks startup with and
without the Arch file capability. It also checks the diagnostics for missing
or unusable signing dependencies.

For the host side of personalization, `prepare-rap` takes the original A3122
9B47 ZIP, a decoded device parameter plist, and a new output path. Build the
native helper against libtatsu and libplist, then run from the repository root:

```sh
cc -std=c17 -O2 tools/firmware/rose/check_rose_builder.c -o ./calvados-rose-builder \
  $(pkg-config --cflags --libs libtatsu-1.0 libplist-2.0)
python3 tools/firmware/rose/package.py prepare-rap A3122-9B47.zip case-parameters.plist \
  private-request.plist --builder ./calvados-rose-builder
calvados firmware inspect-rap-response saved-tss-response
```

Supply the decoded Rap fields from the same case session as the request.
The helper verifies the full ZIP against its catalog digest, follows the
bundle and image filenames in the two Info.plist files, and checks the
case build and version against the manifest and SuperBinary header.
It locates ROSE from the payload table and verifies the SHA-384 digest
of each of the three known components. The device contributes the ECID and
challenge fields. For a manually supplied plist, `Rap,Nonce` must contain
the value required by that request path. The captured dynamic IM4M path maps
its 32-byte nonce hash to `Rap,Nonce` and separately validates its raw nonce.
Supported optional fields retain their plist types. The output is a new
mode-0600 file containing the private request. The terminal report contains
field names only. The command operates on local inputs and does not submit
the request.

The response command accepts XML or binary plist data, including the body
of a successful Apple TSS reply. It returns the byte count for the top-level
`Rap,Ticket`. A successful TSS envelope can contain server metadata such as
`@ServerVersion` and `@ServerConfig`; the parser checks these without treating
them as ticket fields. A refusal or malformed response exits unsuccessfully.
Signature verification and checking the ticket against the case's identity,
challenge and component measurements are separate from parsing the envelope.
The offline fixture uses an opaque test marker and supplies no signing key.

### Replay a case-originated IM4M body

For a saved body, supply its parent firmware asset ID as observed in the same
case session. For example, a firmware offer with ID 1 uses the commands below.

```sh
python3 tools/firmware/rose/package.py prepare-rap A3122-9B47.zip case-request.uarp \
  private-request.plist --im4m-parent 1 --builder ./calvados-rose-builder
calvados firmware replay-rap-reply case-request.uarp saved-tss-response 1
```

A complete capture can also supply the body directly. For example, if the
case on endpoint 1 offered incoming asset 9 during firmware offer 1, use:

```sh
python3 tools/firmware/rose/capture_request.py /path/to/calvados A3122 A3122-9B47.zip \
  1 9 session.trace --parent-asset 1 --prepare-rap private-request.plist \
  --builder ./calvados-rose-builder
```

The supported request contains a single IM4M payload. The observed A3122
body placed only the parent firmware asset ID (`0x88B29102`) in asset
metadata. Its payload metadata held `ROSE`, `Rap`, the ECID, raw nonce,
nonce hash and three component measurements. Request preparation checks the
parent ID against the session and all three SHA-384 measurements against the
selected stock archive. It rejects missing or malformed challenge fields
and unsupported request layouts.

The dynamic IM4M field mapping comes from the arm64e CoreUARP in macOS build 25G76.
The numeric ECID class returns type `0x88B29106` and decodes eight bytes in
network order. The Nonce and NonceHash classes return `0x88B29107` and
`0x88B29108` respectively. The relevant class methods begin at addresses
`0x19fd1028c`, `0x19fd0fe68` and `0x19fd10c0c` in that build.
In the dynamic `im4mCraftTatsuTickets:` path, the 32-byte NonceHash becomes
Tatsu's `Rap,Nonce`; the eight-byte raw nonce is checked separately. The
request also carries `Rap,SocLiveNonce` as a boolean. Each ROSE manifest
entry contains its verified 48-byte `Digest` and, when represented by the
challenge, typed `ESEC`, `EPRO` and `Trusted` booleans. The ordinary
`craftTatsuRequests:` path uses the raw nonce differently; it is not the
dynamic case-offer path.

In the same framework, `processTssResponse:` assigns the selected ticket
to the data of the corresponding payload in the original dynamic asset.
`prepareDynamicAsset:error:` serializes the result. The reply replay checks
that operation in memory for a contiguous, unpadded v2 or v3 template with an
initially empty payload data section. An in-memory accessory echoes the
offer, pulls the result in ranges, and compares the reassembled bytes. The
command reports the ticket and response sizes. The signing service and
hardware are outside this replay. A private Apple response from a live
session contained a 2,550-byte ticket; the corrected parser reconstructed a
3,254-byte IM4M reply from it offline. In a later live session, the case
requested the full reply and confirmed its processing. The independent case
readback after Apply is documented in
[the hardware observations](../../../docs/a3122-case-relay.md#hardware-observations).

## Individual checks

```sh
python3 tools/firmware/rose/package.py compare A3122.zip A3064.zip
calvados firmware replay-rose < tools/firmware/rose/case-discovery.trace
python3 tools/firmware/rose/progress.py A3122 A3122.zip 1 < observations.jsonl
python3 tools/firmware/rose/package.py request-asset A3122 A3122.zip local-request.uarp
python3 tools/firmware/rose/package.py fields local-rap-parameters.plist
```

* **Package comparison.** The two archives share the ROSE data and
  personalization metadata, including the three SHA-384 measurements.
  Their FTAB data differ. The report lists each payload's metadata and data
  ranges. Packaging alone cannot establish which payload a device stages.
  Keep the catalog ZIP for the intended model even where descriptors match.
* **Replay.** Each input line is `rx HEX` or `tx HEX` from the host's point
  of view. HEX contains one complete UARP message including its six-byte
  header, without AACP framing. Preserve outer relays. Insert `reset` when
  the connection or primary changes. Errors identify the input line.
  The historical fixture contains the original inner messages and recorded
  endpoint, with reconstructed outer headers. It includes a protocol-5 reply
  and an incoming MTIC offer. It contains no personalization response.
* **Observation in a later Linux session.** Use the patched daemon with
  `RUST_LOG=off,calvados::rose=debug` as its sole log filter. This observes
  only the daemon's own AACP connection; it cannot monitor a second
  updater. For an existing read-only probe, feed its sent and received
  UARP messages through an anonymous pipe to `firmware replay-rose`.
  Adding the observer creates no UARP messages. Save the redacted output.
  `endpoint: null` means the primary, `1` the case and `2` the other bud.
  A downstream number identifies a route within that session.
* **Range analysis.** Use endpoint `1` for the case and `primary` or `2`
  for the earbuds. The tool matches the normal host offer and its descriptor
  echo before attributing ranges. A response must match a previously observed
  request on that route. It reports repeats individually. Cross-boundary
  reads report only the portion inside ROSE. Both 9B47 offers have the same
  shape, so the operator supplies the archive used by the sender. A matched
  response demonstrates observed traffic. Installation requires a subsequent
  active-version reading from the intended endpoint.
* **Request inventory.** If a complete dynamic SuperBinary is already available
  locally, the inspector recognizes a single IM4M payload and compares
  its known component measurements with the selected stock ZIP. It lists
  field lengths, the parent asset ID when present, and whether the file
  declares ROSE and Rap. A missing measurement stays absent. This parser
  has synthetic tests and was replayed against a complete 704-byte A3122
  request captured in one live session. It does not retrieve the asset or
  authenticate its origin on its own.
* **Reassembly from an existing capture.** If the normal controller already
  pulled the asset, run `python3 tools/firmware/rose/capture_request.py /path/to/calvados A3122 A3122.zip 1 ASSET_ID session.trace`.
  Use the ID of the incoming dynamic offer. The input is a local regular file
  in replay format. The tool passes each frame through the Rust decoder,
  checks direction, endpoint, exact descriptor echo and corresponding ranges,
  and assembles the bytes only in memory. It rejects conflicting retries and
  incomplete transfers, and prints the request inventory described above.
  Metrics and crash-log offers are excluded from this IM4M reassembler. The
  diagnostic size limit is 1 MiB. A metadata-only JSON report cannot
  reconstruct the asset. Keep any original trace private; share the redacted
  inventory.
* **Device parameter inventory.** The input must be an existing top-level
  Rap parameter dictionary, XML or binary plist. The report gives presence,
  type errors and byte lengths for known fields. It distinguishes nonce from
  nonce hash and redacts identifiers and challenge bytes. A well-typed
  dictionary alone cannot establish freshness, origin or eligibility.

The observer associates bulk replies with the latest query on the same
route. An exact acknowledgement and a matching data response are reported
as separate events. A partial set of fields stays unmatched. A correlated
four-byte `0x88B29105` is printed as an unsigned number so its interpretation
can be checked. All other bulk values stay redacted. A dynamic offer's tag
describes the offer. Only the asset contents can establish its payload tag.

The native check uses the public component measurements as inputs to the
[Rose builder in the system libtatsu](https://github.com/libimobiledevice/libtatsu/commit/b4294b5f5358df10a9c5e01e09662ab50d89aacc).
The helper fills in `Rap,SocLiveNonce` only if an older library omits the supplied value.
The original BuildManifest contributes zero Rap measurements; the three
verified entries contribute three. A request flag is distinct from a
ticket issued by Apple. A captured A3122 challenge establishes the request
layout on this hardware; the later live exchange and version readback are
documented in the case relay guide.

### Rap session and HTTPS transport

A Linux controller that owns a case transfer can create one
`session_signer.CaseSigningSession` with its verified A3122 9B47 archive,
outgoing firmware asset ID, native builder and Calvados executable. It consumes
the decoded events and corresponding bytes of that single connection. The owner
must close the object on cancellation, timeout, primary switch or disconnect.
Once the case has echoed the firmware descriptor and supplied a complete
tagged IM4M request, the async `obtain_response()` method checks the parent
ID and all three stock ROSE measurements, then builds and submits the request
once. A retired session discards the response. File replay commands do not call
the signing service.

The transport sends the request to the fixed HTTPS endpoint at gs.apple.com.
It checks the host using the Apple Root CA distributed by [Apple PKI](https://www.apple.com/certificateauthority/).
The PEM in this directory is the published Apple Inc. Root converted from DER.
Its DER SHA-256 is `b0b1730ecbc7ff4505142c49f1295e6eda6bcaed7e2c68c5be91b5a11001f024`.
The startup check compares that digest before opening Bluetooth and rejects
a bundle with extra certificates. This trust configuration applies only to this request. The native builder,
curl and the Rust response parser exchange device-specific data in memory on
Linux. The returned envelope has passed transport authentication and the Rust
format checks. Accessory-side ticket validation and installation require a
case UARP response and a subsequent version check.

The opt-in Linux `daemon-rap PAIRED_BT_ADDRESS ZIP` mode follows events on the
daemon's selected paired connection and can pass a matching case session to a
private worker. It remains a passive diagnostic. The separate
`daemon-case-9b47 PAIRED_BT_ADDRESS CASE_ZIP BUDS_ZIP` mode first offers the
original A3064 9B47 earbud package with a bumped advertised version to hold
the Bluetooth link across a lid close. It serves at most 10% of the original
FTAB and never stages the earbud offer; the hold expires after about 30
minutes. Start with both earbuds in the open, USB-C-powered case. Close
the lid when the daemon logs `case may now be closed`. Once the case
appears as downstream endpoint 1 and discovery finds an eligible running version, this
mode offers the separately verified stock A3122 package. It serves the
original ROSE payload. The opt-in case sender can also read a bounded
`MTIC` or `CRSH` asset and confirm receipt before stock requests continue;
one live `CRSH` receipt preceded stock requests, but causality remains
unproven. `CRSH` is discarded after reading, and a receipt confirmation may
allow the case to release it.
When the case offers IM4M, the signer maps the captured fields as described
above, requests a ticket from Apple, and offers the reply as a host-originated
IM4M asset in the same UARP session. Parent staging requires the case to
confirm the ticket. The normal earbud updater and Android do not enter this
mode. An explicit cancellation also covers later connections in the same
daemon invocation. Replies to keepalive queries leave the transfer's idle
deadline unchanged. Earlier live sessions exposed two parser errors: challenge fields were
expected in the wrong metadata scope, then a
successful Apple reply was rejected because it contained server metadata.
Both parser paths and the resulting IM4M reply have been replayed offline,
including the private Apple response. In the successful live session the case
requested the complete reply, confirmed processing and staged the parent
asset. Calvados acknowledged processing (`0x0F`), sent Apply Staged Assets
(`0x0A`) on the same relay, and received `0x0B status=0, flags=1`. A new
read-only Bluetooth session returned active case version 9.1.47.0, pending
version 0.0.0.0 and last error 0/0. The challenge, request and ticket remain
private.
