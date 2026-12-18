#!/bin/sh
# Static and dry-run checks for the POSIX one-line installer.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
SCRIPT=$ROOT/get-limina.sh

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
check_dry_run immutable LIMINA_TEST_ID=steamos LIMINA_VERSION=0.4.0
check_dry_run immutable LIMINA_TEST_ID=nixos LIMINA_TEST_LIKE=none LIMINA_VERSION=0.4.0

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
