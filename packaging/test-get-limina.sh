#!/bin/sh
# Static and dry-run checks for the POSIX one-line installer.
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
SCRIPT=$ROOT/get-limina.sh
TMP_BASE=$(mktemp -d "${TMPDIR:-/tmp}/limina-get-test.XXXXXX")
trap 'rm -rf "$TMP_BASE"' EXIT HUP INT TERM
# The family dry-run cases exercise the published amd64 asset layout; the
# aarch64/arm64 rejection below overrides this explicitly.
LIMINA_TEST_MACHINE=x86_64
export LIMINA_TEST_MACHINE

sh -n "$SCRIPT"
if command -v dash >/dev/null 2>&1; then
    dash -n "$SCRIPT"
fi
if command -v shellcheck >/dev/null 2>&1; then
    shellcheck --shell=sh "$SCRIPT"
fi

if grep -nE '\[\[|(^|[;&|])[[:space:]]*source[[:space:]]|(^|[;&|])[[:space:]]*local[[:space:]]|declare[[:space:]]' "$SCRIPT"; then
    printf 'bashism found in %s\n' "$SCRIPT" >&2
    exit 1
fi

# Piped execution must never consume its own stdin as an answer. Every read
# must explicitly target the controlling terminal.
if awk '/[^[:alnum:]_]read[[:space:]]/ && $0 !~ /<\/dev\/tty/ { print; bad=1 } END { exit bad ? 0 : 1 }' "$SCRIPT"; then
    printf 'read without /dev/tty redirection in %s\n' "$SCRIPT" >&2
    exit 1
fi

if grep -nE '/home/|/Users/|192\.168\.|172\.(1[6-9]|2[0-9]|3[01])\.|10\.[0-9]+\.[0-9]+\.[0-9]+' "$SCRIPT"; then
    printf 'hardcoded local data found in %s\n' "$SCRIPT" >&2
    exit 1
fi

check_dry_run() {
    expected=$1
    shift
    output=$(env "$@" sh "$SCRIPT" --dry-run)
    case "$output" in
        *"family=$expected"*) ;;
        *)
            printf 'expected family=%s, got: %s\n' "$expected" "$output" >&2
            exit 1
            ;;
    esac
}

check_dry_run apt LIMINA_TEST_ID=ubuntu LIMINA_TEST_LIKE=debian LIMINA_VERSION=0.4.0
check_dry_run dnf LIMINA_TEST_ID=fedora LIMINA_TEST_LIKE=fedora LIMINA_VERSION=0.4.0
check_dry_run pacman LIMINA_TEST_ID=arch LIMINA_TEST_LIKE=none LIMINA_VERSION=v0.4.0
check_dry_run ostree LIMINA_TEST_ID=silverblue LIMINA_TEST_LIKE=none LIMINA_VERSION=0.4.0
check_dry_run ostree LIMINA_TEST_ID=kinoite LIMINA_TEST_LIKE=none LIMINA_VERSION=0.4.0
check_dry_run ostree LIMINA_TEST_ID=bazzite LIMINA_TEST_LIKE=none LIMINA_VERSION=0.4.0
check_dry_run steamos LIMINA_TEST_ID=steamos LIMINA_TEST_LIKE=none LIMINA_VERSION=0.4.0
check_dry_run nixos LIMINA_TEST_ID=nixos LIMINA_TEST_LIKE=none LIMINA_VERSION=0.4.0

# os-release values may be single- or double-quoted; the parser must handle
# both rather than only stripping double quotes.
printf "ID='ubuntu'\nID_LIKE='debian'\n" >"$TMP_BASE/os-release-single"
output=$(env LIMINA_TEST_OS_RELEASE="$TMP_BASE/os-release-single" LIMINA_VERSION=0.4.0 \
    sh "$SCRIPT" --dry-run)
case "$output" in
    *family=apt*) ;;
    *) printf 'single-quoted os-release failed: %s\n' "$output" >&2; exit 1 ;;
esac
printf 'ID="fedora"\nID_LIKE="fedora"\n' >"$TMP_BASE/os-release-double"
output=$(env LIMINA_TEST_OS_RELEASE="$TMP_BASE/os-release-double" LIMINA_VERSION=0.4.0 \
    sh "$SCRIPT" --dry-run)
case "$output" in
    *family=dnf*) ;;
    *) printf 'double-quoted os-release failed: %s\n' "$output" >&2; exit 1 ;;
esac

# Release packages exist for amd64 only; arm64/aarch64 hosts must be rejected
# instead of constructing a package name that is never published.
for machine in aarch64 arm64; do
    set +e
    output=$(env LIMINA_TEST_MACHINE="$machine" LIMINA_TEST_ID=ubuntu \
        LIMINA_TEST_LIKE=debian LIMINA_VERSION=0.4.0 sh "$SCRIPT" --dry-run 2>&1)
    status=$?
    set -e
    if [ "$status" -ne 1 ]; then
        printf '%s must be rejected with exit 1, got %s\n' "$machine" "$status" >&2
        exit 1
    fi
    case "$output" in
        *"amd64 (x86_64) only"*) ;;
        *) printf '%s rejection message missing: %s\n' "$machine" "$output" >&2; exit 1 ;;
    esac
done

for id in steamos nixos; do
    set +e
    LIMINA_TEST_ID=$id LIMINA_TEST_LIKE=none LIMINA_VERSION=0.4.0 \
        sh "$SCRIPT" >/dev/null 2>&1
    status=$?
    set -e
    if [ "$status" -ne 2 ]; then
        printf '%s must be rejected with exit 2, got %s\n' "$id" "$status" >&2
        exit 1
    fi
done

if ! grep -q 'rpm-ostree install --idempotent' "$SCRIPT"; then
    printf 'ostree layering path is missing from %s\n' "$SCRIPT" >&2
    exit 1
fi
if ! grep -q 'SystemCallFilter=@system-service' "$ROOT/systemd/limina-helper.service"; then
    printf 'helper systemd syscall allowlist is missing\n' >&2
    exit 1
fi
if ! grep -q '/run/ostree-booted' "$ROOT/install.sh"; then
    printf 'source installer does not reject immutable layouts\n' >&2
    exit 1
fi

env LIMINA_TEST_ID=ubuntu LIMINA_TEST_LIKE=debian sh "$SCRIPT" --help >/dev/null

# Simulate curl | sh: stdin is the script body, so a read() would consume the
# wrong stream. The dry run must complete without touching stdin.
piped=$(LIMINA_TEST_ID=ubuntu LIMINA_TEST_LIKE=debian LIMINA_VERSION=0.4.0 \
    sh -c 'cat "$1" | sh -s -- --dry-run' _ "$SCRIPT")
case "$piped" in
    *family=apt*) ;;
    *) printf 'piped dry run failed: %s\n' "$piped" >&2; exit 1 ;;
esac

printf 'get-limina checks passed\n'
