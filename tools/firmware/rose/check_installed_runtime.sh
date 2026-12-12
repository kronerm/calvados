#!/bin/sh
# Exercise a copy of an installed prefix with Arch's file capability. All
# mounts and file capabilities are confined to an unprivileged user namespace.
set -eu
if [ "$#" -ne 1 ]; then
    echo "usage: $0 INSTALLED_PREFIX" >&2
    exit 2
fi
prefix=$(realpath "$1")
stage=$(mktemp -d)
trap 'rmdir "$stage"' EXIT
unshare --user --map-root-user --mount --net --pid --fork --mount-proc \
    sh -eu -s -- "$prefix" "$stage" <<'INSIDE'
prefix=$1
stage=$2
mount -t tmpfs -o size=256m tmpfs "$stage"
bin="$stage/bin/calvados"
rap="$stage/lib/calvados/rap"
mkdir -p "$stage/bin" "$rap"
cp "$prefix/bin/calvados" "$bin"
cp -r "$prefix/lib/calvados/rap/." "$rap/"

run() {
    setpriv --securebits +noroot,+noroot_locked "$bin" "$@"
}
must_fail() {
    expected=$1
    shift
    if run "$@" >"$stage/result" 2>&1 || ! grep -F "$expected" "$stage/result"; then
        echo "missing expected diagnostic for $*: $expected" >&2
        exit 1
    fi
}

# On a nosuid mount even a broken controller would appear to pass. Prove the
# namespace actually grants exactly CAP_NET_RAW on an ordinary exec.
cp /usr/bin/cat "$stage/cap-status"
setcap cap_net_raw+ep "$stage/cap-status"
setpriv --securebits +noroot,+noroot_locked "$stage/cap-status" /proc/self/status >"$stage/status"
grep -Eq '^CapEff:[[:space:]]+0*2000$' "$stage/status"

run firmware check-case-runtime
setcap cap_net_raw+ep "$bin"
run firmware check-case-runtime

# Inspect the actual controller, Python worker and their builder child.
mv "$rap/rose-builder" "$rap/rose-builder.saved"
cat > "$rap/rose-builder" <<'PROBE'
#!/usr/bin/python3 -I
from pathlib import Path
import os
import sys
pid = os.getpid()
for _ in range(3):
    fields = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/status").read_text().splitlines())
    if int(fields["NoNewPrivs"]) != 1 or any(int(fields[key], 16) for key in
                                              ("CapEff", "CapPrm", "CapInh", "CapAmb")):
        sys.exit(1)
    pid = int(fields["PPid"])
os.execv(__file__ + ".saved", sys.argv)
PROBE
chmod 755 "$rap/rose-builder"
run firmware check-case-runtime
mv "$rap/rose-builder.saved" "$rap/rose-builder"

# Both case modes must report the preflight failure ahead of even opening
# the (deliberately absent) archive. None of these commands can reach BlueZ.
mv "$rap/rose-builder" "$rap/rose-builder.saved"
must_fail 'rose-builder or its shared libraries' daemon-rap 00:11:22:33:44:55 /missing-case.zip
must_fail 'rose-builder or its shared libraries' daemon-case-9b47 00:11:22:33:44:55 /missing-case.zip /missing-buds.zip
mv "$rap/rose-builder.saved" "$rap/rose-builder"
mv "$rap/session_signer.py" "$rap/session_signer.saved"
must_fail 'isolated Python helpers' firmware check-case-runtime
mv "$rap/session_signer.saved" "$rap/session_signer.py"
mv "$rap/apple-root.pem" "$rap/apple-root.saved"
echo invalid >"$rap/apple-root.pem"
must_fail 'Apple root certificate' firmware check-case-runtime
mv "$rap/apple-root.saved" "$rap/apple-root.pem"
: >"$stage/empty"
mount --bind "$stage/empty" /usr/bin/curl
must_fail 'curl with HTTPS support' firmware check-case-runtime
umount /usr/bin/curl
libtatsu=$(ldd "$rap/rose-builder" | awk '/libtatsu\.so/ {print $3}')
test -f "$libtatsu"
mount --bind "$stage/empty" "$libtatsu"
must_fail 'rose-builder or its shared libraries' firmware check-case-runtime
echo 'Installed case runtime passed with and without CAP_NET_RAW, including missing dependencies.'
INSIDE
