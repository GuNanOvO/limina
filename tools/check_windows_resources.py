#!/usr/bin/env python3
"""Verify bilingual Windows VERSIONINFO resources in built Limina executables.

Usage: python3 tools/check_windows_resources.py path/to/*.exe

The four Windows binaries must embed both English (040904b0) and Simplified
Chinese (080404b0) StringFileInfo blocks with matching metadata and the
documented FileDescription values, plus both translations in VarFileInfo.
"""
from __future__ import annotations

import struct
import sys
from pathlib import Path

EXPECTED_DESCRIPTIONS = {
    "limina-agent.exe": ("Limina Desktop", "Limina 桌面应用"),
    "limina-node.exe": ("Limina Service", "Limina 后台服务"),
    "limina-helper.exe": ("Limina Input Helper", "Limina 输入引擎"),
    "limina.exe": ("Limina CLI", "Limina 命令行工具"),
}
EXPECTED_INTERNAL_NAMES = {
    "limina-agent.exe": "limina-agent",
    "limina-node.exe": "limina-node",
    "limina-helper.exe": "limina-helper",
    "limina.exe": "limina",
}
SHARED_FIELDS = (
    "CompanyName",
    "FileVersion",
    "InternalName",
    "LegalCopyright",
    "OriginalFilename",
    "ProductName",
    "ProductVersion",
)


class ResourceError(ValueError):
    pass


def _align4(value: int) -> int:
    return (value + 3) & ~3


def _u16(data: bytes, offset: int) -> int:
    if offset + 2 > len(data):
        raise ResourceError("truncated PE resource")
    return struct.unpack_from("<H", data, offset)[0]


def _u32(data: bytes, offset: int) -> int:
    if offset + 4 > len(data):
        raise ResourceError("truncated PE resource")
    return struct.unpack_from("<I", data, offset)[0]


def _parse_version_block(data: bytes, offset: int) -> tuple[dict, int]:
    start = offset
    length = _u16(data, offset)
    value_length = _u16(data, offset + 2)
    value_type = _u16(data, offset + 4)
    if length < 6 or start + length > len(data):
        raise ResourceError("invalid VERSIONINFO block length")
    offset += 6
    chars: list[str] = []
    while offset + 2 <= start + length:
        code = _u16(data, offset)
        offset += 2
        if code == 0:
            break
        chars.append(chr(code))
    else:
        raise ResourceError("unterminated VERSIONINFO key")
    key = "".join(chars)
    offset = _align4(offset)
    value = None
    if value_type == 1:
        end = offset + value_length * 2
        if end > len(data):
            raise ResourceError("truncated VERSIONINFO string value")
        raw = data[offset:end]
        value = raw.decode("utf-16le", "replace").split("\0", 1)[0]
        offset = _align4(end)
    elif value_length:
        end = offset + value_length
        if end > len(data):
            raise ResourceError("truncated VERSIONINFO binary value")
        value = data[offset:end]
        offset = _align4(end)
    children = []
    block_end = start + length
    while offset + 6 <= block_end:
        child_len = _u16(data, offset)
        if child_len < 6 or offset + child_len > block_end:
            break
        child, used_end = _parse_version_block(data, offset)
        children.append(child)
        offset = _align4(used_end)
    return {"key": key, "value": value, "children": children}, block_end


def _rva_to_offset(rva: int, sections: list[tuple[int, int, int, int]]) -> int:
    for virtual, virtual_size, raw_pointer, raw_size in sections:
        if virtual <= rva < virtual + max(virtual_size, raw_size):
            return raw_pointer + rva - virtual
    raise ResourceError(f"RVA {rva:#x} is outside every PE section")


def _version_root(pe: bytes) -> dict:
    if pe[:2] != b"MZ" or len(pe) < 0x40:
        raise ResourceError("not a PE executable")
    pe_offset = _u32(pe, 0x3C)
    if pe[pe_offset : pe_offset + 4] != b"PE\0\0":
        raise ResourceError("missing PE signature")
    coff = pe_offset + 4
    section_count = _u16(pe, coff + 2)
    optional_size = _u16(pe, coff + 16)
    optional = coff + 20
    magic = _u16(pe, optional)
    data_directory = optional + (112 if magic == 0x20B else 96)
    resource_rva = _u32(pe, data_directory + 2 * 8)
    if not resource_rva:
        raise ResourceError("PE has no resource directory")
    sections = []
    section_table = optional + optional_size
    for index in range(section_count):
        entry = section_table + index * 40
        virtual_size, virtual_address, raw_size, raw_pointer = struct.unpack_from(
            "<IIII", pe, entry + 8
        )
        sections.append((virtual_address, virtual_size, raw_pointer, raw_size))
    resource_base = _rva_to_offset(resource_rva, sections)

    def directory(offset: int) -> list[tuple[int, int, bool]]:
        named = _u16(pe, resource_base + offset + 12)
        identified = _u16(pe, resource_base + offset + 14)
        entries = []
        for index in range(named + identified):
            name_or_id, target = struct.unpack_from(
                "<II", pe, resource_base + offset + 16 + index * 8
            )
            is_dir = bool(target & 0x80000000)
            entries.append((name_or_id, target & 0x7FFFFFFF, is_dir))
        return entries

    for type_id, type_offset, type_is_dir in directory(0):
        if type_id != 16 or not type_is_dir:
            continue
        for _, id_offset, id_is_dir in directory(type_offset):
            if not id_is_dir:
                continue
            for _, data_offset, data_is_dir in directory(id_offset):
                if data_is_dir:
                    continue
                data_entry = resource_base + data_offset
                data_rva, size = struct.unpack_from("<II", pe, data_entry)
                data_start = _rva_to_offset(data_rva, sections)
                payload = pe[data_start : data_start + size]
                root, _ = _parse_version_block(payload, 0)
                return root
    raise ResourceError("PE has no VERSIONINFO resource")


def _collect_string_tables(node: dict, out: dict[str, dict[str, str]]) -> None:
    if node["key"] == "StringFileInfo":
        for table in node["children"]:
            out[table["key"]] = {
                child["key"]: child["value"] or "" for child in table["children"]
            }
        return
    for child in node["children"]:
        _collect_string_tables(child, out)


def _translation_words(node: dict) -> list[int]:
    for child in node["children"]:
        if child["key"] == "VarFileInfo":
            for var in child["children"]:
                if var["key"] == "Translation":
                    value = var["value"]
                    if isinstance(value, bytes) and len(value) % 2 == 0:
                        return list(struct.unpack(f"<{len(value) // 2}H", value))
    return []


def check_executable(path: Path) -> list[str]:
    errors: list[str] = []
    try:
        root = _version_root(path.read_bytes())
    except (OSError, ResourceError) as exc:
        return [f"{path}: {exc}"]
    tables: dict[str, dict[str, str]] = {}
    _collect_string_tables(root, tables)
    for language in ("040904b0", "080404b0"):
        if language not in tables:
            errors.append(f"{path.name}: missing StringFileInfo {language}")
    if errors:
        return errors
    english = tables["040904b0"]
    chinese = tables["080404b0"]
    name = path.name.lower()
    expected = EXPECTED_DESCRIPTIONS.get(name)
    if expected is None:
        errors.append(f"{path}: unexpected executable name (expected one of {sorted(EXPECTED_DESCRIPTIONS)})")
        return errors
    for field in SHARED_FIELDS:
        for language, table in (("040904b0", english), ("080404b0", chinese)):
            if not table.get(field):
                errors.append(f"{path.name}: missing or empty {field} in {language}")
        if english.get(field) and chinese.get(field) and english.get(field) != chinese.get(field):
            errors.append(
                f"{path.name}: {field} differs between languages "
                f"({english.get(field)!r} vs {chinese.get(field)!r})"
            )
    if english.get("ProductName") != "Limina" or chinese.get("ProductName") != "Limina":
        errors.append(f"{path.name}: ProductName must be Limina in both languages")
    expected_internal = EXPECTED_INTERNAL_NAMES[name]
    for language, table in (("040904b0", english), ("080404b0", chinese)):
        if table.get("InternalName") != expected_internal:
            errors.append(
                f"{path.name}: InternalName {table.get('InternalName')!r} does not match {expected_internal!r} in {language}"
            )
        if table.get("OriginalFilename") != name:
            errors.append(
                f"{path.name}: OriginalFilename {table.get('OriginalFilename')!r} does not match {name!r} in {language}"
            )
    actual = (english.get("FileDescription"), chinese.get("FileDescription"))
    if actual != expected:
        errors.append(
            f"{path.name}: FileDescription {actual!r} does not match {expected!r}"
        )
    translations = _translation_words(root)
    required_pairs = {(0x0409, 1200), (0x0804, 1200)}
    actual_pairs = {
        (translations[index], translations[index + 1])
        for index in range(0, len(translations) - 1, 2)
    }
    if not required_pairs.issubset(actual_pairs):
        errors.append(f"{path.name}: missing Translation pairs {sorted(required_pairs)}")
    return errors


def main(argv: list[str]) -> int:
    if len(argv) < 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    errors: list[str] = []
    checked = 0
    for raw in argv[1:]:
        path = Path(raw)
        if path.is_dir():
            found = {
                entry.name.lower(): entry
                for entry in path.iterdir()
                if entry.is_file() and entry.suffix.lower() == ".exe"
            }
            for required in sorted(EXPECTED_DESCRIPTIONS):
                if required not in found:
                    errors.append(f"{path}: missing executable {required}")
            for name in sorted(set(found) - set(EXPECTED_DESCRIPTIONS)):
                errors.append(f"{path}: unexpected executable {found[name].name}")
            paths = [found[name] for name in sorted(found) if name in EXPECTED_DESCRIPTIONS]
        elif path.is_file():
            paths = [path]
        else:
            errors.append(f"{path}: not a file or directory")
            paths = []
        for executable in paths:
            checked += 1
            errors.extend(check_executable(executable))
    if errors:
        for error in errors:
            print(error, file=sys.stderr)
        return 1
    print(f"Windows VERSIONINFO resources OK ({checked} executable(s))")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
