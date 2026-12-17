#!/usr/bin/env python3
"""Render Scoop and winget manifests for a signed Windows release ZIP."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
from pathlib import Path
from typing import NoReturn

SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")
PLACEHOLDER_RE = re.compile(r"__[A-Z0-9_]+__")

REPO_ROOT = Path(__file__).resolve().parents[2]
TEMPLATES_DIR = REPO_ROOT / "packaging" / "windows"
TEMPLATES = {
    "limina.json": TEMPLATES_DIR / "limina.json",
    "limina.yaml": TEMPLATES_DIR / "limina.yaml",
}
REQUIRED_PLACEHOLDERS = ("__VERSION__", "__SHA256__")


def fail(message: str) -> NoReturn:
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def validate_version(version: str) -> None:
    if not SEMVER_RE.fullmatch(version):
        fail(f"invalid semver version {version!r} (expected e.g. 1.2.3 or 1.2.3-beta.1)")


def expected_zip_name(version: str) -> str:
    return f"limina-{version}-windows-x86_64.zip"


def validate_zip_and_digest(version: str, zip_path: Path, expected_sha256: str | None) -> str:
    if not zip_path.is_file():
        fail(f"release ZIP not found: {zip_path}")

    expected_name = expected_zip_name(version)
    if zip_path.name != expected_name:
        if "unsigned" in zip_path.name:
            fail(
                "refusing unsigned Windows artifact for package-manager manifests: "
                f"expected signed {expected_name!r}, got {zip_path.name!r}"
            )
        if "dev" in zip_path.name.lower():
            fail(
                "refusing dev Windows artifact for package-manager manifests: "
                f"expected signed {expected_name!r}, got {zip_path.name!r}"
            )
        fail(
            f"Windows ZIP naming mismatch: expected {expected_name!r}, got {zip_path.name!r}; "
            "package-manager manifests may only point at the signed release ZIP"
        )

    digest = hashlib.sha256()
    with zip_path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    actual_sha256 = digest.hexdigest()

    if expected_sha256 is not None:
        if not SHA256_RE.fullmatch(expected_sha256):
            fail(f"invalid SHA-256 {expected_sha256!r}: expected 64 hexadecimal characters")
        if expected_sha256.lower() != actual_sha256:
            fail(
                f"SHA-256 mismatch for {zip_path}: expected {expected_sha256.lower()}, "
                f"actual {actual_sha256}"
            )

    return actual_sha256


def render_template(name: str, template_path: Path, version: str, sha256: str) -> tuple[str, str]:
    try:
        template = template_path.read_text(encoding="utf-8")
    except OSError as exc:
        fail(f"cannot read template {template_path}: {exc}")

    for placeholder in REQUIRED_PLACEHOLDERS:
        if placeholder not in template:
            fail(f"template {template_path} is missing placeholder {placeholder}")

    rendered = template.replace("__VERSION__", version).replace("__SHA256__", sha256)
    unresolved = sorted(set(PLACEHOLDER_RE.findall(rendered)))
    if unresolved:
        fail(f"template {template_path} has unresolved placeholders: {', '.join(unresolved)}")

    return name, rendered


def validate_rendered_scoop(name: str, rendered: str, version: str, sha256: str) -> None:
    try:
        data = json.loads(rendered)
    except json.JSONDecodeError as exc:
        fail(f"rendered {name} is not valid JSON: {exc}")
    if data.get("version") != version:
        fail(f"rendered {name} version mismatch: {data.get('version')!r} != {version!r}")
    arch = data.get("architecture", {}).get("64bit", {})
    expected_url = (
        f"https://github.com/GuNanOvO/limina/releases/download/v{version}/"
        f"{expected_zip_name(version)}"
    )
    if arch.get("url") != expected_url:
        fail(f"rendered {name} URL mismatch: {arch.get('url')!r} != {expected_url!r}")
    if arch.get("hash") != sha256:
        fail(f"rendered {name} hash mismatch: {arch.get('hash')!r} != {sha256!r}")


def validate_rendered_winget(name: str, rendered: str, version: str, sha256: str) -> None:
    expected_lines = [
        f"PackageVersion: {version}",
        f"InstallerUrl: https://github.com/GuNanOvO/limina/releases/download/v{version}/{expected_zip_name(version)}",
        f"InstallerSha256: {sha256}",
    ]
    lines = [line.strip() for line in rendered.splitlines()]
    for expected in expected_lines:
        if expected not in lines:
            fail(f"rendered {name} is missing expected line: {expected}")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Render Scoop and winget manifests from the signed Windows release ZIP."
    )
    parser.add_argument("--version", required=True, help="release semver version without leading v")
    parser.add_argument("--zip", required=True, type=Path, help="path to signed Windows release ZIP")
    parser.add_argument("--output-dir", required=True, type=Path, help="directory for rendered manifests")
    parser.add_argument(
        "--sha256",
        default=None,
        help="optional expected SHA-256 of the ZIP; must match the computed digest",
    )
    args = parser.parse_args()

    version = args.version.strip()
    validate_version(version)
    sha256 = validate_zip_and_digest(version, args.zip, args.sha256)

    output_dir = args.output_dir
    rendered_files: dict[str, str] = {}
    for name, template_path in TEMPLATES.items():
        target = output_dir / name
        if target.resolve() == template_path.resolve():
            fail(f"refusing to overwrite manifest template in place: {template_path}")
        _, rendered = render_template(name, template_path, version, sha256)
        if name.endswith(".json"):
            validate_rendered_scoop(name, rendered, version, sha256)
        else:
            validate_rendered_winget(name, rendered, version, sha256)
        rendered_files[name] = rendered

    output_dir.mkdir(parents=True, exist_ok=True)
    for name, rendered in rendered_files.items():
        target = output_dir / name
        target.write_text(rendered, encoding="utf-8")
        print(f"wrote {target}")

    print(f"version: {version}")
    print(f"zip sha256: {sha256}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
