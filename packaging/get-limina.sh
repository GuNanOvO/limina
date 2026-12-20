#!/bin/sh
# One-line Limina installer. POSIX sh only; safe when piped from curl.
set -eu

REPO_BASE=${LIMINA_REPO_BASE:-}
VERSION=${LIMINA_VERSION:-}
DRY_RUN=0
for arg in "$@"; do
    case "$arg" in
        --dry-run) DRY_RUN=1 ;;
        -h|--help)
            printf '%s\n' \
                "Usage: LIMINA_VERSION=<version> [LIMINA_REPO_BASE=<url>] sh get-limina.sh [--dry-run]" \
                "The default source is the GitHub release download URL for the requested version."
            exit 0
            ;;
        *) printf 'get-limina: unknown option: %s\n' "$arg" >&2; exit 2 ;;
    esac
done

value_from_os_release() {
    key=$1
    os_release=${LIMINA_TEST_OS_RELEASE:-/etc/os-release}
    if [ -r "$os_release" ]; then
        sed -n "s/^${key}=//p" "$os_release" | head -n 1 \
            | sed -e 's/^"//' -e 's/"$//' -e "s/^'//" -e "s/'\$//"
    fi
}

ID_VALUE=${LIMINA_TEST_ID:-$(value_from_os_release ID)}
LIKE_VALUE=${LIMINA_TEST_LIKE:-$(value_from_os_release ID_LIKE)}
VARIANT_VALUE=$(value_from_os_release VARIANT_ID)
[ -n "$ID_VALUE" ] || ID_VALUE=unknown

family=none
case " $ID_VALUE $LIKE_VALUE " in
    *debian*|*ubuntu*|*linuxmint*|*pop*) family=apt ;;
    *fedora*|*rhel*|*centos*|*nobara*) family=dnf ;;
    *arch*|*manjaro*|*endeavouros*) family=pacman ;;
    *nixos*) family=nixos ;;
    *silverblue*|*kinoite*|*bazzite*) family=ostree ;;
    *steamos*) family=steamos ;;
esac
if [ -z "${LIMINA_TEST_ID:-}" ]; then
    if [ -e /run/ostree-booted ]; then
        family=ostree
    fi
    case "$VARIANT_VALUE" in
        silverblue|kinoite|bazzite) family=ostree ;;
    esac
fi
case "$ID_VALUE" in
    silverblue|kinoite|bazzite) family=ostree ;;
    steamos) family=steamos ;;
esac

MACHINE=${LIMINA_TEST_MACHINE:-$(uname -m)}
case "$MACHINE" in
    x86_64|amd64) DEB_ARCH=amd64; RPM_ARCH=x86_64; ARCH_ARCH=x86_64 ;;
    aarch64|arm64)
        printf 'get-limina: release packages for %s are not published; assets are amd64 (x86_64) only.\n' "$MACHINE" >&2
        printf 'Build a package from source on this host with packaging/nfpm/build.sh, or use an amd64 machine.\n' >&2
        exit 1
        ;;
    *) printf 'get-limina: unsupported architecture: %s\n' "$MACHINE" >&2; exit 1 ;;
esac

if [ -z "$VERSION" ]; then
    printf 'get-limina: set LIMINA_VERSION to the release version (for example LIMINA_VERSION=0.4.0).\n' >&2
    exit 1
fi
VERSION=${VERSION#v}
case "$VERSION" in
    *[!A-Za-z0-9._-]*) printf 'get-limina: invalid version: %s\n' "$VERSION" >&2; exit 1 ;;
esac
REPO_BASE=${REPO_BASE%/}
if [ -z "$REPO_BASE" ]; then
    REPO_BASE="https://github.com/GuNanOvO/limina/releases/download/v${VERSION}"
fi

ASSET=
case "$family" in
    apt) ASSET="limina_${VERSION}_${DEB_ARCH}.deb" ;;
    dnf) ASSET="limina-${VERSION}-1.${RPM_ARCH}.rpm" ;;
    pacman) ASSET="limina-${VERSION}-1-${ARCH_ARCH}.pkg.tar.zst" ;;
    ostree) ASSET="limina-${VERSION}-1.${RPM_ARCH}.rpm" ;;
esac

if [ "$DRY_RUN" = 1 ]; then
    printf 'family=%s version=%s asset=%s source=%s\n' "$family" "$VERSION" "$ASSET" "$REPO_BASE"
    exit 0
fi

case "$family" in
    nixos)
        cat >&2 <<'NIXOS'
NixOS does not consume RPM/DEB packages and has no supported Limina package path yet.
Use a mutable Linux host/VM for now; a native NixOS module is future work. See:
  https://github.com/GuNanOvO/limina/blob/main/packaging/README.md
NIXOS
        exit 2
        ;;
    steamos)
        cat >&2 <<'STEAMOS'
SteamOS uses an immutable A/B image and does not support package layering.
Install Limina on a mutable Linux host/VM, or use a containerized workflow.
Do not disable the read-only root to force-install Limina. See:
  https://github.com/GuNanOvO/limina/blob/main/packaging/README.md
STEAMOS
        exit 2
        ;;
esac

if [ "$family" = "none" ]; then
    printf 'get-limina: unsupported distribution: %s %s\n' "$ID_VALUE" "$LIKE_VALUE" >&2
    printf 'Release packages: %s\n' "$REPO_BASE" >&2
    exit 1
fi

if [ "$(id -u)" -eq 0 ]; then
    SUDO=
elif command -v sudo >/dev/null 2>&1; then
    SUDO=sudo
elif command -v doas >/dev/null 2>&1; then
    SUDO=doas
else
    printf 'get-limina: root privileges are required (install sudo or run as root).\n' >&2
    exit 1
fi

run_as_root() {
    if [ -n "$SUDO" ]; then
        "$SUDO" "$@"
    else
        "$@"
    fi
}

if ! command -v curl >/dev/null 2>&1; then
    printf 'get-limina: curl is required.\n' >&2
    exit 1
fi

TMPDIR_INSTALL=$(mktemp -d "${TMPDIR:-/tmp}/limina-install.XXXXXX")
trap 'rm -rf "$TMPDIR_INSTALL"' EXIT HUP INT TERM

printf 'Downloading %s from %s\n' "$ASSET" "$REPO_BASE"
curl --fail --location --silent --show-error \
    "$REPO_BASE/$ASSET" --output "$TMPDIR_INSTALL/$ASSET"
curl --fail --location --silent --show-error \
    "$REPO_BASE/SHA256SUMS" --output "$TMPDIR_INSTALL/SHA256SUMS"

EXPECTED=$(awk -v target="$ASSET" '
    { name=$2; sub(/^\*/, "", name); sub(/^\.\//, "", name); if (name == target) { print $1; exit } }
' "$TMPDIR_INSTALL/SHA256SUMS")
if [ -z "$EXPECTED" ]; then
    printf 'get-limina: SHA256SUMS has no entry for %s\n' "$ASSET" >&2
    exit 1
fi
if ! printf '%s  %s\n' "$EXPECTED" "$TMPDIR_INSTALL/$ASSET" | sha256sum --check --status -; then
    printf 'get-limina: SHA256 mismatch for %s\n' "$ASSET" >&2
    exit 1
fi

case "$family" in
    apt)
        run_as_root apt-get update || printf 'get-limina: apt index refresh failed; trying the local package anyway\n' >&2
        run_as_root apt-get install --yes "$TMPDIR_INSTALL/$ASSET"
        ;;
    dnf)
        run_as_root dnf install --assumeyes "$TMPDIR_INSTALL/$ASSET"
        ;;
    pacman)
        run_as_root pacman -U --noconfirm "$TMPDIR_INSTALL/$ASSET"
        ;;
    ostree)
        if ! command -v rpm-ostree >/dev/null 2>&1; then
            printf 'get-limina: rpm-ostree is required for this immutable system.\n' >&2
            exit 1
        fi
        run_as_root rpm-ostree install --idempotent "$TMPDIR_INSTALL/$ASSET"
        printf 'Limina was layered into the next deployment. Reboot, then run: sudo limina setup\n'
        exit 0
        ;;
esac

if [ -r /dev/tty ] && [ -w /dev/tty ]; then
    printf '\nLimina is installed. Run the privileged setup now? [y/N] ' >/dev/tty
    ANSWER=
    read -r ANSWER </dev/tty || ANSWER=
    case "$ANSWER" in
        y|Y|yes|YES)
            if command -v limina >/dev/null 2>&1; then
                run_as_root limina setup || printf 'Setup did not complete; run: sudo limina setup\n' >&2
            else
                printf 'Run: sudo limina setup\n' >&2
            fi
            ;;
        *) printf 'Run when ready: sudo limina setup\n' ;;
    esac
else
    printf 'Run the privileged setup: sudo limina setup\n'
fi
