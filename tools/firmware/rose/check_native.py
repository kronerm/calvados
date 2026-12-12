"""Exercise the local libtatsu builder without a transport or a TSS call."""
import argparse
import plistlib
import subprocess
import tempfile
from pathlib import Path

from package import rap_request_bytes


def check_device_request(binary, measured, components):
    # An unsigned value above INT64_MAX and explicit false booleans must
    # survive both binary plist decoding and libtatsu's typed copy helpers.
    device = {"Rap,BoardID": 3, "Rap,ChipID": 7, "Rap,ECID": (1 << 63) + 1,
              "Rap,Nonce": b"synthetic-challenge", "Rap,ProductionMode": False,
              "Rap,SecurityDomain": 1, "Rap,SecurityMode": True,
              "Rap,FdrRootCaDigest": bytes(range(48))}
    ignored = {"Rap,NonceHash": b"hash-only", "@Rap,Ticket": False,
               "Rap,RTKitOS": {"Digest": b"wrong"}, "Unknown": "private-marker"}
    with tempfile.TemporaryDirectory() as tmp:
        params = Path(tmp) / "device.plist"
        command = [binary, "--device-request", measured, params]

        def run(fields):
            params.write_bytes(plistlib.dumps(fields, fmt=plistlib.FMT_BINARY))
            return subprocess.run(command, capture_output=True, timeout=5)

        # Older libtatsu relies on the helper to preserve this optional flag.
        for flag in ({}, {"Rap,SocLiveNonce": False}, {"Rap,SocLiveNonce": True}):
            expected = components | device | flag
            result = run(device | flag | ignored)
            result.check_returncode()
            doc = plistlib.loads(result.stdout)
            copied = {k: v for k, v in doc.items() if k.startswith("Rap,")}
            if (copied != expected or any(type(copied[k]) is not type(v) for k, v in expected.items())
                    or doc.get("@Rap,Ticket") is not True or "Unknown" in doc or result.stderr):
                raise ValueError("device request did not preserve the selected fields")
        # Exercise the native reader on the same input via inherited memfds.
        # libtatsu may generate new request metadata on every invocation.
        device["Rap,SocLiveNonce"] = False
        expected = components | device
        in_memory = plistlib.loads(rap_request_bytes(components, device | ignored, binary))
        if (in_memory.get("@Rap,Ticket") is not True or "Unknown" in in_memory or
                {k: v for k, v in in_memory.items() if k.startswith("Rap,")} != expected):
            raise ValueError("in-memory native request did not preserve the selected fields")

        dynamic = {key: value | {"ESEC": True, "EPRO": False, "Trusted": True}
                   for key, value in components.items()}
        generated = plistlib.loads(rap_request_bytes(components, device | {"Manifest": dynamic}, binary))
        if ({k: v for k, v in generated.items() if k.startswith("Rap,")} != dynamic | device
                or any(type(generated[key][flag]) is not bool for key in dynamic
                       for flag in ("ESEC", "EPRO", "Trusted"))):
            raise ValueError("dynamic measurement attributes were not copied")
        for bad in (dynamic | {"Rap,RTKitOS": dynamic["Rap,RTKitOS"] | {"ESEC": 1}},
                    dynamic | {"Rap,RTKitOS": dynamic["Rap,RTKitOS"] | {"Other": True}},
                    dynamic | {"Rap,RTKitOS": dynamic["Rap,RTKitOS"] | {"Digest": bytes(48)}}):
            try:
                rap_request_bytes(components, device | {"Manifest": bad}, binary)
            except ValueError:
                pass
            else:
                raise ValueError("invalid dynamic measurement accepted")

        nonce = {"Rap,Nonce": device["Rap,Nonce"]}
        ecid = {"Rap,ECID": device["Rap,ECID"]}
        invalid = [ecid, nonce, ecid | {"Rap,NonceHash": b"hash-only"},
                   nonce | {"Rap,ECID": 0}, nonce | {"Rap,ECID": -1},
                   nonce | {"Rap,ECID": True}, ecid | {"Rap,Nonce": b""},
                   ecid | {"Rap,Nonce": "private-marker"}, device | {"Rap,SecurityMode": 1},
                   device | {"Rap,SecurityDomain": -1}, device | {"Rap,FdrRootCaDigest": b""}]
        for fields in invalid:
            result = run(fields)
            if (not result.returncode or result.stdout
                    or result.stderr != b"invalid Rose components or device parameters\n"):
                raise ValueError("invalid input accepted or unredacted diagnostic")

        # Only the canonical device plist from the checked frontend belongs
        # on this internal interface. The old manifest modes also accept XML.
        for raw in [plistlib.dumps(device), b"x" * (1024 * 1024 + 1)]:
            params.write_bytes(raw)
            result = subprocess.run(command, capture_output=True, timeout=5)
            if not result.returncode or result.stdout:
                raise ValueError("unexpected device input format or size accepted")

        params.write_bytes(plistlib.dumps(device, fmt=plistlib.FMT_BINARY))
        replaced = Path(tmp) / "invalid-components.plist"
        for manifest in [{}, components | {"Rap,ECID": 3},
                         components | {"Rap,RTKitOS": {"Digest": b"short"}},
                         components | {"Rap,RTKitOS": components["Rap,RTKitOS"] | {"ESEC": 1}},
                         components | {"Rap,RTKitOS": components["Rap,RTKitOS"] | {"Other": True}}]:
            replaced.write_bytes(plistlib.dumps(manifest))
            result = subprocess.run([binary, "--device-request", replaced, params],
                                    capture_output=True, timeout=5)
            if not result.returncode or result.stdout:
                raise ValueError("invalid Rose measurements accepted")

        output = Path(tmp) / "should-stay-empty"
        with output.open("wb") as stream:
            result = subprocess.run(command, stdout=stream, stderr=subprocess.PIPE, timeout=5)
        if not result.returncode or output.stat().st_size:
            raise ValueError("private request emitted without a pipe")
        print("Native Rose request with synthetic device fields passed; invalid inputs rejected")


def check(binary, directory):
    identity = directory / "apple-identity.plist"
    measured = directory / "measured-components.plist"
    expected = plistlib.loads(measured.read_bytes())
    for name, args, components in [("BuildManifest", [], {}), ("ROSE", [measured], expected)]:
        result = subprocess.run([binary, identity, *args], capture_output=True, check=True)
        request = plistlib.loads(result.stdout)
        actual = {k: v for k, v in request.items() if k.startswith("Rap,")}
        if request.get("@Rap,Ticket") is not True or actual != components:
            raise ValueError(f"{name}: unexpected native request fields")
        print(f"{name}: {len(actual)} verified component measurements; no device fields")

    check_device_request(binary, measured, expected)


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("builder", type=Path)
    cli.add_argument("input_directory", type=Path)
    args = cli.parse_args()
    check(args.builder.resolve(), args.input_directory)
