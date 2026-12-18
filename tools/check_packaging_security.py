#!/usr/bin/env python3
"""Static checks for the installation-time minimum-privilege controls.

Installation-time service ACLs, polkit scope, and desktop lifecycle wiring are
easy to widen or disconnect accidentally. Keep their shapes asserted in CI
without requiring a Windows host or a running polkit/systemd session.
"""
from __future__ import annotations

import re
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WINDOWS_INSTALLER = ROOT / "packaging/windows/install-service.ps1"
WINDOWS_MSI = ROOT / "packaging/windows/limina.wxs"
WINDOWS_STATUS = ROOT / "packaging/windows/service-status.ps1"
AGENT_UNIT = ROOT / "packaging/systemd/limina-agent.service"
SETUP_SCRIPT = ROOT / "packaging/limina-setup.sh"
AGENT_SETTINGS = ROOT / "crates/limina-agent/src/settings.rs"
WINDOWS_PLATFORM = ROOT / "crates/limina-agent/src/platform/windows.rs"
UNIX_PLATFORM = ROOT / "crates/limina-agent/src/platform/unix.rs"
POLKIT_RULE = ROOT / "packaging/polkit/50-limina-helper.rules"
NFPM = ROOT / "packaging/nfpm.yaml"
SOURCE_INSTALL = ROOT / "packaging/install.sh"
CI = ROOT / ".github/workflows/ci.yml"
EXPECTED_POLKIT_DST = "/usr/share/polkit-1/rules.d/50-limina-helper.rules"
WIX_NS = "{http://wixtoolset.org/schemas/v4/wxs}"
INTERACTIVE_SID = "S-1-2-1"
REQUIRED_INTERACTIVE_RIGHTS = ("CC", "LC", "SW", "RP", "WP", "LO", "CR", "RC")
SDDL_RE = re.compile(r'D:\([^"\r\n]+\)')


class CheckError(ValueError):
    pass


def fail(message: str) -> None:
    raise CheckError(message)


def read(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8")
    except OSError as error:
        fail(f"cannot read {path}: {error}")


def windows_sddl() -> str:
    installer = read(WINDOWS_INSTALLER)
    matches = SDDL_RE.findall(installer)
    if len(matches) != 1:
        fail(f"{WINDOWS_INSTALLER} must contain exactly one SDDL literal")
    sddl = matches[0]
    if "sc.exe" not in installer or "sdset" not in installer:
        fail(f"{WINDOWS_INSTALLER} must apply the SDDL with sc.exe sdset")
    return sddl


def msi_sddl() -> str:
    try:
        tree = ET.parse(WINDOWS_MSI)
    except ET.ParseError as error:
        fail(f"{WINDOWS_MSI} is not valid XML: {error}")
    root = tree.getroot()
    services = [
        element
        for element in root.iter(f"{WIX_NS}ServiceInstall")
        if element.get("Name") == "LiminaNode"
    ]
    if len(services) != 1:
        fail(f"{WINDOWS_MSI} must define exactly one LiminaNode ServiceInstall")
    permissions = list(services[0].findall(f"{WIX_NS}PermissionEx"))
    if len(permissions) != 1:
        fail("LiminaNode ServiceInstall must contain exactly one PermissionEx")
    sddl = permissions[0].get("Sddl")
    if not sddl:
        fail("LiminaNode PermissionEx must set Sddl")
    return sddl


def check_windows_sddl(sddl: str) -> None:
    if msi_sddl() != sddl:
        fail("install-service.ps1 and limina.wxs must use the same service SDDL")
    for sid, required in (
        ("SY", ()),
        ("BA", ()),
        (INTERACTIVE_SID, REQUIRED_INTERACTIVE_RIGHTS),
    ):
        pattern = re.compile(rf"\(A;;([^;]*);;;{re.escape(sid)}\)")
        matching = pattern.findall(sddl)
        if len(matching) != 1:
            fail(f"SDDL must have exactly one allow ACE for {sid}")
        rights = matching[0]
        for right in required:
            if right not in rights:
                fail(f"SDDL ACE for {sid} is missing {right}")
    interactive = re.search(
        rf"\(A;;([^;]*);;;{re.escape(INTERACTIVE_SID)}\)", sddl
    )
    if interactive is None:
        fail(f"SDDL is missing the {INTERACTIVE_SID} allow ACE")
    for forbidden in ("DC", "WD", "WO", "SD"):
        if forbidden in interactive.group(1):
            fail(f"SDDL ACE for {INTERACTIVE_SID} must not grant {forbidden}")
    for broad in (
        "IU",
        "AU",
        "WD",
        "BU",
        "S-1-5-4",
        "S-1-5-11",
        "S-1-5-32-545",
    ):
        if re.search(rf";;;{re.escape(broad)}\)", sddl):
            fail(f"service SDDL must not grant broad principal {broad}")
    status = read(WINDOWS_STATUS)
    if "sdshow" not in status:
        fail(f"{WINDOWS_STATUS} must expose the effective service ACL")


def check_linux_polkit() -> None:
    rule = read(POLKIT_RULE)
    for token in (
        "org.freedesktop.systemd1.manage-units",
        "limina-helper.service",
        '"start"',
        '"stop"',
        "subject.local",
        "subject.active",
    ):
        if token not in rule:
            fail(f"polkit rule is missing {token}")
    if rule.count("polkit.addRule") != 1 or rule.count("return polkit.Result.YES") != 1:
        fail("polkit rule must contain exactly one narrow allow rule")
    if "return polkit.Result.NO" in rule:
        fail("polkit rule should not deny unrelated actions")
    nfpm = read(NFPM)
    if POLKIT_RULE.name not in nfpm or EXPECTED_POLKIT_DST not in nfpm:
        fail("nfpm.yaml must install the polkit rule at the vendor rules path")
    install = read(SOURCE_INSTALL)
    if POLKIT_RULE.name not in install or EXPECTED_POLKIT_DST not in install:
        fail("packaging/install.sh must install the polkit rule at the vendor rules path")
    ci = read(CI)
    if "tools/check_packaging_security.py" not in ci:
        fail("Linux CI must run tools/check_packaging_security.py")


def check_lifecycle() -> None:
    setup = read(SETUP_SCRIPT)
    for token in (
        "--autostart",
        "systemctl enable limina-helper.socket limina-system.service",
        "systemctl disable limina-system.service limina-helper.socket",
        "systemctl --user enable limina-agent.service limina-bridge.service",
        "systemctl --user disable limina-agent.service limina-bridge.service",
    ):
        if token not in setup:
            fail(f"limina-setup autostart mode is missing {token}")
    settings = read(AGENT_SETTINGS)
    if "crate::platform::service::set_startup" not in settings:
        fail("Settings::set_autostart must update service startup")
    windows = read(WINDOWS_PLATFORM)
    for token in (
        "config {} start= {start}",
        'let start = if enabled { "auto" } else { "demand" };',
        "JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE",
    ):
        if token not in windows:
            fail(f"Windows service startup switch is missing {token}")
    unix = read(UNIX_PLATFORM)
    if '"--autostart"' not in unix:
        fail("Unix service startup switch must call limina-setup --autostart")
    unit = read(AGENT_UNIT)
    if "ExecStopPost=-/usr/bin/systemctl --user stop limina-bridge.service" not in unit:
        fail("agent unit must stop the bridge after failure/exit")


def main() -> int:
    try:
        check_windows_sddl(windows_sddl())
        check_linux_polkit()
        check_lifecycle()
    except CheckError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    print("packaging security checks passed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
