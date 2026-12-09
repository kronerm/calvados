"""Exercise the local libtatsu builder without a transport or a TSS call."""
import argparse
import plistlib
import subprocess
from pathlib import Path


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


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("builder", type=Path)
    cli.add_argument("input_directory", type=Path)
    args = cli.parse_args()
    check(args.builder.resolve(), args.input_directory)
