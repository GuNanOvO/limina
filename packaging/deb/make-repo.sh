#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"
VERSION="${VERSION:-0.3.10}"
ARCH="${ARCH:-amd64}"
DEB="$ROOT/dist/deb/limina_${VERSION}_${ARCH}.deb"
REPO="$ROOT/dist/apt"
[ -f "$DEB" ] || { echo "build the .deb first: packaging/deb/build.sh" >&2; exit 1; }

rm -rf "$REPO"
mkdir -p "$REPO/pool/main/l/limina"
cp "$DEB" "$REPO/pool/main/l/limina/"
cd "$REPO"
dpkg-scanpackages --multiversion pool /dev/null > Packages
gzip -9 -c Packages > Packages.gz
cat > Release <<RELEASE
Origin: Limina
Label: Limina
Suite: stable
Codename: limina
Architectures: $ARCH
Components: main
Description: Limina local APT repository
RELEASE
apt-ftparchive release . >> Release
echo "Repository: $REPO"
echo "Add: deb [trusted=yes] file:$REPO ./"
