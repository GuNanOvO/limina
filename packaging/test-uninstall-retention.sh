#!/bin/sh
# Exercise the uninstall retention contract without touching host paths.
#
# The hook reads LIMINA_PURGE_TEST_ROOT as a prefix and refuses to run host
# operations while that test switch is set. Every layout below lives under a
# fresh temporary directory.
set -eu

ROOT="$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)"
HOOK="$ROOT/packaging/nfpm/postremove.sh"

TMP_BASE="$(mktemp -d "${TMPDIR:-/tmp}/limina-retention.XXXXXX")"
TMP_ROOT="$(CDPATH='' cd -- "$TMP_BASE" && pwd -P)"
trap 'rm -rf "$TMP_BASE"' EXIT HUP INT TERM

CURRENT_UID="$(id -u)"
CURRENT_HOME="$(getent passwd "$CURRENT_UID" | cut -d: -f6)"
TARGET_UID="$CURRENT_UID"
TARGET_USER_HOME="$CURRENT_HOME"
USE_TEST_HOME=0
if [ "$CURRENT_UID" -eq 0 ] || [ -z "$CURRENT_HOME" ] \
    || [ "$CURRENT_HOME" = / ] || [ "$CURRENT_HOME" = /root ]; then
    TARGET_UID=1000
    TARGET_USER_HOME=/home/limina-retention
    USE_TEST_HOME=1
fi

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

assert_file() {
    [ -f "$1" ] || fail "expected file: $1"
}

assert_absent() {
    if [ -e "$1" ] || [ -L "$1" ]; then
        fail "expected path to be absent: $1"
    fi
}

write_layout() {
    uid="${1:-$TARGET_UID}"
    home="${2:-$TARGET_USER_HOME}"
    rm -rf "${TMP_ROOT:?}/etc" "${TMP_ROOT:?}/var" "${TMP_ROOT:?}/home" \
        "${TMP_ROOT:?}/root" "${TMP_ROOT:?}/real-state" "${TMP_ROOT:?}/real-user-config" \
        "${TMP_ROOT:?}/real-home" "${TMP_ROOT:?}/env-target"
    mkdir -p "$TMP_ROOT/etc/limina" "$TMP_ROOT/var/lib/limina"
    mkdir -p "$TMP_ROOT$home/.config/limina"
    mkdir -p "$TMP_ROOT$home/.config/autostart" \
        "$TMP_ROOT$home/.config/systemd/user"
    {
        printf 'LIMINA_TARGET_UID=%s\n' "$uid"
        printf 'LIMINA_SEAT=seat0\n'
        printf 'LIMINAD_ARGS=--discovery\n'
    } >"$TMP_ROOT/etc/limina/limina.env"
    printf 'secret identity\n' >"$TMP_ROOT/var/lib/limina/identity.key"
    printf 'certificate\n' >"$TMP_ROOT/var/lib/limina/tls.cert"
    printf 'peer records\n' >"$TMP_ROOT/var/lib/limina/peers.toml"
    printf 'network records\n' >"$TMP_ROOT/var/lib/limina/networks.toml"
    printf 'alignment\n' >"$TMP_ROOT/var/lib/limina/alignment.toml"
    printf '{"window":"state"}\n' >"$TMP_ROOT$home/.config/limina/agent.json"
    printf '[Desktop Entry]\nName=Limina\n' \
        >"$TMP_ROOT$home/.config/autostart/limina.desktop"
    printf '[Unit]\nDescription=Limina agent\n' \
        >"$TMP_ROOT$home/.config/systemd/user/limina-agent.service"
    printf '[Unit]\nDescription=Limina bridge\n' \
        >"$TMP_ROOT$home/.config/systemd/user/limina-bridge.service"
}

assert_preserved() {
    assert_file "$TMP_ROOT/etc/limina/limina.env"
    assert_file "$TMP_ROOT/var/lib/limina/identity.key"
    assert_file "$TMP_ROOT/var/lib/limina/tls.cert"
    assert_file "$TMP_ROOT/var/lib/limina/peers.toml"
    assert_file "$TMP_ROOT/var/lib/limina/networks.toml"
    assert_file "$TMP_ROOT/var/lib/limina/alignment.toml"
    assert_file "$TMP_ROOT$TARGET_USER_HOME/.config/limina/agent.json"
    assert_file "$TMP_ROOT$TARGET_USER_HOME/.config/autostart/limina.desktop"
    assert_file "$TMP_ROOT$TARGET_USER_HOME/.config/systemd/user/limina-agent.service"
    assert_file "$TMP_ROOT$TARGET_USER_HOME/.config/systemd/user/limina-bridge.service"
}

assert_purged() {
    assert_absent "$TMP_ROOT/etc/limina/limina.env"
    assert_absent "$TMP_ROOT/var/lib/limina/identity.key"
    assert_absent "$TMP_ROOT/var/lib/limina/tls.cert"
    assert_absent "$TMP_ROOT/var/lib/limina/peers.toml"
    assert_absent "$TMP_ROOT/var/lib/limina/networks.toml"
    assert_absent "$TMP_ROOT/var/lib/limina/alignment.toml"
    assert_absent "$TMP_ROOT$TARGET_USER_HOME/.config/limina/agent.json"
    assert_absent "$TMP_ROOT$TARGET_USER_HOME/.config/autostart/limina.desktop"
    assert_absent "$TMP_ROOT$TARGET_USER_HOME/.config/systemd/user/limina-agent.service"
    assert_absent "$TMP_ROOT$TARGET_USER_HOME/.config/systemd/user/limina-bridge.service"
}

run_hook() {
    mode="$1"
    purge="${2:-0}"
    hook_home="${3:-$TARGET_USER_HOME}"
    unset LIMINA_PURGE
    unset LIMINA_PURGE_TEST_HOME
    LIMINA_PURGE_TEST=1
    LIMINA_PURGE_TEST_ROOT="$TMP_ROOT"
    export LIMINA_PURGE_TEST LIMINA_PURGE_TEST_ROOT
    if [ "$purge" = 1 ]; then
        LIMINA_PURGE=1
        export LIMINA_PURGE
    fi
    if [ "$USE_TEST_HOME" = 1 ] || [ "${3:-}" ]; then
        LIMINA_PURGE_TEST_HOME="$hook_home"
        export LIMINA_PURGE_TEST_HOME
    fi
    sh "$HOOK" "$mode"
}

sh -n "$HOOK"

# The install/upgrade hook may create and fix ownership under the state
# directory, but it must never remove the configured env file or state tree.
POSTINSTALL="$ROOT/packaging/nfpm/postinstall.sh"
if grep -nE '(rm|mv)[[:space:]]+.*(/etc/limina/limina\.env|/var/lib/limina)' "$POSTINSTALL"; then
    fail "postinstall hook contains a destructive data operation"
fi

# Upgrades never purge, even if the caller exports the purge switch. Both the
# Debian postrm upgrade token and the RPM postun upgrade argument are covered.
write_layout
run_hook upgrade 1 >/dev/null
assert_preserved
run_hook 1 1 >/dev/null
assert_preserved
run_hook abort-upgrade 1 >/dev/null
assert_preserved
run_hook abort-remove 1 >/dev/null
assert_preserved

# A normal remove, and the RPM/Arch uninstall argument without the explicit
# purge switch, preserve config and pairings for a later reinstall.
write_layout
run_hook remove >/dev/null
assert_preserved
run_hook 0 >/dev/null
assert_preserved

# A Debian purge removes root configuration, state, and the target user's
# Limina config. Re-running it is idempotent.
write_layout
run_hook purge >/dev/null
assert_purged
assert_absent "$TMP_ROOT/var/lib/limina"
run_hook purge >/dev/null
assert_purged

# RPM uses the uninstall argument; Arch's post_remove may pass no mode. Both
# require the explicit LIMINA_PURGE=1 switch.
write_layout
run_hook 0 1 >/dev/null
assert_purged
write_layout
run_hook "" 1 >/dev/null
assert_purged

# An unrelated file in /etc/limina survives; the directory and file are not
# removed by a glob.
write_layout
printf 'site local\n' >"$TMP_ROOT/etc/limina/site.conf"
run_hook purge >/dev/null
assert_file "$TMP_ROOT/etc/limina/site.conf"
assert_absent "$TMP_ROOT/etc/limina/limina.env"
assert_absent "$TMP_ROOT/var/lib/limina"

# A symlinked env file is unlinked, never read or followed; the desktop user
# configuration is skipped because the target UID cannot be trusted.
write_layout
mv "$TMP_ROOT/etc/limina/limina.env" "$TMP_ROOT/env-target"
ln -s ../../env-target "$TMP_ROOT/etc/limina/limina.env"
run_hook purge >/dev/null 2>&1
assert_absent "$TMP_ROOT/etc/limina/limina.env"
assert_file "$TMP_ROOT/env-target"
assert_absent "$TMP_ROOT/var/lib/limina"
assert_file "$TMP_ROOT$TARGET_USER_HOME/.config/limina/agent.json"

# A symlinked state directory is refused before anything is deleted.
write_layout
mv "$TMP_ROOT/var/lib/limina" "$TMP_ROOT/real-state"
ln -s ../real-state "$TMP_ROOT/var/lib/limina"
if run_hook purge >"$TMP_BASE/state.log" 2>&1; then
    fail "purge accepted a symlinked state directory"
fi
grep -q 'nothing removed' "$TMP_BASE/state.log" \
    || fail "symlinked state did not report an aborted purge"
assert_file "$TMP_ROOT/real-state/identity.key"
[ -L "$TMP_ROOT/var/lib/limina" ] || fail "state symlink was removed"
assert_file "$TMP_ROOT/etc/limina/limina.env"
assert_file "$TMP_ROOT$TARGET_USER_HOME/.config/limina/agent.json"

# A symlinked user config is unlinked, but its target is never followed.
write_layout
mv "$TMP_ROOT$TARGET_USER_HOME/.config/limina" "$TMP_ROOT/real-user-config"
ln -s "$TMP_ROOT/real-user-config" "$TMP_ROOT$TARGET_USER_HOME/.config/limina"
run_hook purge >/dev/null
assert_absent "$TMP_ROOT$TARGET_USER_HOME/.config/limina"
assert_file "$TMP_ROOT/real-user-config/agent.json"
assert_absent "$TMP_ROOT/var/lib/limina"

# Invalid/root UIDs are refused for user data; root state is still purged.
write_layout 0
if run_hook purge >"$TMP_BASE/uid.log" 2>&1; then
    :
else
    fail "purge failed for an invalid target UID"
fi
assert_absent "$TMP_ROOT/etc/limina/limina.env"
assert_absent "$TMP_ROOT/var/lib/limina"
assert_file "$TMP_ROOT$TARGET_USER_HOME/.config/limina/agent.json"
grep -q 'refusing to remove desktop user configuration' "$TMP_BASE/uid.log" \
    || fail "invalid UID did not report a refusal"

# A root or shared home path is refused even when a test home is supplied.
write_layout "$TARGET_UID" /root
if run_hook purge 0 /root >"$TMP_BASE/home.log" 2>&1; then
    :
else
    fail "purge failed for a root home"
fi
assert_absent "$TMP_ROOT/var/lib/limina"
assert_file "$TMP_ROOT/root/.config/limina/agent.json"
grep -q 'refusing to remove desktop user configuration' "$TMP_BASE/home.log" \
    || fail "root home did not report a refusal"

# A symlinked home is not traversed for user configuration.
write_layout
mv "$TMP_ROOT$TARGET_USER_HOME" "$TMP_ROOT/real-home"
ln -s "$TMP_ROOT/real-home" "$TMP_ROOT$TARGET_USER_HOME"
if run_hook purge >"$TMP_BASE/symlink-home.log" 2>&1; then
    :
else
    fail "purge failed for a symlinked home"
fi
assert_absent "$TMP_ROOT/var/lib/limina"
assert_file "$TMP_ROOT/real-home/.config/limina/agent.json"
grep -q 'refusing to remove desktop user configuration' "$TMP_BASE/symlink-home.log" \
    || fail "symlinked home did not report a refusal"

# Without the test switch, a non-root purge must fail before touching paths.
if [ "$(id -u)" -ne 0 ]; then
    if env -u LIMINA_PURGE_TEST -u LIMINA_PURGE_TEST_ROOT LIMINA_PURGE=1 \
        sh "$HOOK" purge >"$TMP_BASE/root.log" 2>&1; then
        fail "non-root purge succeeded"
    fi
    grep -q 'run as root' "$TMP_BASE/root.log" || fail "non-root purge did not report root requirement"
fi

# A normal reinstall after a preservation-only remove still has all state.
write_layout
run_hook remove >/dev/null
assert_preserved
run_hook upgrade 1 >/dev/null
assert_preserved

printf 'uninstall retention checks passed\n'
