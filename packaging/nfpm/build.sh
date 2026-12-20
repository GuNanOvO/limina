#!/usr/bin/env bash
# Build release binaries and produce .deb, .rpm, and Arch packages from the
# single packaging/nfpm.yaml config. Runs from the repository root; requires
# nfpm v2.49+ and a Rust toolchain.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)}"
VERSION="${VERSION#v}"
ARCH="${ARCH:-amd64}"
OUT="${OUT:-$ROOT/dist/packages}"
NFPM="${NFPM:-nfpm}"
CARGO="${CARGO:-cargo}"

command -v "$NFPM" >/dev/null 2>&1 || {
    echo "error: nfpm not found; install nfpm v2.49+ or set NFPM=/path/to/nfpm" >&2
    exit 1
}
command -v "$CARGO" >/dev/null 2>&1 || {
    echo "error: cargo not found; set CARGO=/path/to/cargo" >&2
    exit 1
}
[ -n "$VERSION" ] || {
    echo "error: could not determine VERSION" >&2
    exit 1
}

case "$ARCH" in
    amd64)
        RPM_ARCH=x86_64
        ARCH_ARCH=x86_64
        ;;
    arm64 | aarch64)
        RPM_ARCH=aarch64
        ARCH_ARCH=aarch64
        ;;
    *)
        echo "error: unsupported ARCH '$ARCH' (expected amd64 or arm64)" >&2
        exit 1
        ;;
esac

# Keep the bridge alone: eframe/winit enable wayland-sys' system client
# feature, which would make the shipped bridge use libwayland instead of its
# pure-Rust backend.
# Explicit -p selection matters: a bare --bin filter still resolves features
# for every workspace member, which would pull limina-agent's system Wayland
# features into the bridge build.
"$CARGO" build --release --locked -p limina-bridge
if grep -q 'wayland-sys feature "client"' \
    < <("$CARGO" tree -p limina-bridge -e features -i wayland-sys 2>/dev/null); then
    echo "error: limina-bridge selected the system libwayland backend" >&2
    exit 1
fi
"$CARGO" build --release --locked -p limina-node -p limina-cli -p limina-helper
"$CARGO" build --release --locked -p limina-agent

check_version() {
    binary="$1"
    reported="$("$ROOT/target/release/$binary" --version | awk '{print $2}' | sed 's/^v//')"
    if [ "$reported" != "$VERSION" ]; then
        echo "error: $binary reports $reported, expected $VERSION" >&2
        exit 1
    fi
}
check_version limina-node
check_version limina
check_version limina-agent
check_version limina-bridge
check_version limina-helper

export VERSION ARCH
if [ -z "${SOURCE_DATE_EPOCH:-}" ] && command -v git >/dev/null 2>&1; then
    SOURCE_DATE_EPOCH="$(git log -1 --format=%ct 2>/dev/null || true)"
    export SOURCE_DATE_EPOCH
fi

rm -rf "$OUT"
mkdir -p "$OUT"

"$NFPM" package -f packaging/nfpm.yaml -p deb \
    -t "$OUT/limina_${VERSION}_${ARCH}.deb"
"$NFPM" package -f packaging/nfpm.yaml -p rpm \
    -t "$OUT/limina-${VERSION}-1.${RPM_ARCH}.rpm"
"$NFPM" package -f packaging/nfpm.yaml -p archlinux \
    -t "$OUT/limina-${VERSION}-1-${ARCH_ARCH}.pkg.tar.zst"

(
    cd "$OUT"
    sha256sum ./*.deb ./*.rpm ./*.pkg.tar.zst >SHA256SUMS
)
echo "Packages: $OUT"
