# Builds the Linux daemon from this checkout: `makepkg -si`. A same-version
# rebuild reinstalls. A debug build, quick to rebuild; CI publishes release
# builds (CALVADOS_PROFILE=release, the workspace's LTO profile).
pkgname=calvados
# From git tags (tools/version.sh), like the Android app's version, so both
# order the same: 0.1.0 < 0.1.0.r43.g… < 0.1.1alpha1 < 0.1.1.
pkgver=$(cd "${startdir:-.}" && tools/version.sh | cut -d' ' -f1)
pkgrel=1
pkgdesc='AirPods daemon: battery, ear detection, audio handoff between hosts'
arch=(x86_64 aarch64)
license=(MIT)
# libcap: setcap in the install script.
depends=(bluez dbus gcc-libs glibc libcap libpipewire)
makedepends=(cargo clang libplist libtatsu pkgconf)
optdepends=('python: case Rap signing helper' 'curl: case Rap HTTPS transport'
            'libtatsu: build an Apple Rap request' 'libplist: encode a Rap request')
install=calvados.install
# !lto: makepkg's LTO turns libspa's C shim into bitcode rust-lld can't link.
# !debug: no split debug package (makepkg strips the binary).
options=(!lto !debug)


prepare() {
  cd "$startdir"
  export RUSTUP_TOOLCHAIN=stable
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}

_profile=${CALVADOS_PROFILE:-dev}

build() {
  cd "$startdir"
  export RUSTUP_TOOLCHAIN=stable CARGO_TARGET_DIR="$srcdir/target"
  cargo build --frozen --profile "$_profile" -p linux
  ${CC:-cc} -std=c17 ${CPPFLAGS:-} ${CFLAGS:-} tools/firmware/rose/check_rose_builder.c \
    -o "$srcdir/rose-builder" ${LDFLAGS:-} $(pkg-config --cflags --libs libtatsu-1.0 libplist-2.0)
}

package() {
  local out=$_profile
  [[ $out == dev ]] && out=debug
  install -Dm755 "$srcdir/target/$out/calvados" "$pkgdir/usr/bin/calvados"
  local rapdir="$pkgdir/usr/lib/calvados/rap"
  install -Dm755 "$srcdir/rose-builder" "$rapdir/rose-builder"
  local helper
  for helper in daemon_signer.py session_signer.py capture_request.py package.py apple_tss.py apple-root.pem; do
    install -m644 "$startdir/tools/firmware/rose/$helper" "$rapdir/"
  done
  sed 's|%h/.local/bin|/usr/bin|' "$startdir/crates/linux/dist/calvados.service" |
    install -Dm644 /dev/stdin "$pkgdir/usr/lib/systemd/user/calvados.service"
  install -d "$pkgdir/usr/share/calvados"
  cp -r --no-preserve=ownership "$startdir/crates/linux/dist/noctalia" "$pkgdir/usr/share/calvados/"
}
