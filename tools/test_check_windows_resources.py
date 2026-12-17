#!/usr/bin/env python3
"""Regression tests for tools/check_windows_resources.py validation logic."""
from __future__ import annotations

import io
import struct
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest import mock

import check_windows_resources as checker

SHARED = {
    "CompanyName": "Limina",
    "FileVersion": "0.4.0",
    "InternalName": "limina-agent",
    "LegalCopyright": "MIT OR Apache-2.0",
    "OriginalFilename": "limina-agent.exe",
    "ProductName": "Limina",
    "ProductVersion": "0.4.0",
}


def node(key: str, value=None, children=()):
    return {"key": key, "value": value, "children": list(children)}


def version_tree(
    *,
    en_description: str = "Limina Desktop",
    zh_description: str = "Limina 桌面应用",
    shared: dict[str, str] | None = None,
    translations=(0x0409, 1200, 0x0804, 1200),
    include_chinese: bool = True,
    internal: str = "limina-agent",
    filename: str = "limina-agent.exe",
):
    fields = dict(SHARED if shared is None else shared)
    fields["InternalName"] = internal
    fields["OriginalFilename"] = filename

    def table(language: str, description: str | None):
        children = [
            node(field, value)
            for field, value in sorted(fields.items())
            if value is not None
        ]
        if description is not None:
            children.append(node("FileDescription", description))
        return node(language, children=children)

    string_tables = [node("StringFileInfo", children=[table("040904b0", en_description)])]
    if include_chinese:
        string_tables[0]["children"].append(table("080404b0", zh_description))
    translation_bytes = struct.pack(f"<{len(translations)}H", *translations)
    return node(
        "VS_VERSION_INFO",
        b"",
        [
            *string_tables,
            node(
                "VarFileInfo",
                children=[node("Translation", translation_bytes)],
            ),
        ],
    )


class ResourceCheckerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.path = Path(self.temp.name) / "limina-agent.exe"
        self.path.write_bytes(b"fixture")

    def check(self, tree, path: Path | None = None) -> list[str]:
        with mock.patch.object(checker, "_version_root", return_value=tree):
            return checker.check_executable(path or self.path)

    def test_valid_tree_passes(self):
        self.assertEqual(self.check(version_tree()), [])

    def test_missing_chinese_block_fails(self):
        errors = self.check(version_tree(include_chinese=False))
        self.assertTrue(any("080404b0" in error for error in errors), errors)

    def test_unknown_filename_fails(self):
        renamed = Path(self.temp.name) / "mystery.exe"
        renamed.write_bytes(b"fixture")
        errors = self.check(version_tree(), renamed)
        self.assertTrue(any("unexpected executable name" in error for error in errors), errors)

    def test_empty_shared_field_fails_in_both_languages(self):
        missing = dict(SHARED)
        missing["CompanyName"] = ""
        errors = self.check(version_tree(shared=missing))
        self.assertEqual(sum("CompanyName" in error for error in errors), 2, errors)

    def test_missing_translation_pair_fails(self):
        errors = self.check(version_tree(translations=(0x0409, 1200)))
        self.assertTrue(any("Translation" in error for error in errors), errors)

    def test_wrong_description_fails(self):
        errors = self.check(version_tree(zh_description="Limina 桌面"))
        self.assertTrue(any("FileDescription" in error for error in errors), errors)

    def test_directory_requires_all_four_binaries(self):
        stderr = io.StringIO()
        with redirect_stderr(stderr):
            with mock.patch.object(checker, "check_executable", return_value=[]):
                result = checker.main(["check", self.temp.name])
        self.assertEqual(result, 1)
        self.assertIn("missing executable limina-node.exe", stderr.getvalue())

    def test_directory_with_all_four_binaries_runs(self):
        files = [
            ("limina-agent.exe", "Limina Desktop", "Limina 桌面应用", "limina-agent"),
            ("limina-node.exe", "Limina Service", "Limina 后台服务", "limina-node"),
            ("limina-helper.exe", "Limina Input Helper", "Limina 输入引擎", "limina-helper"),
            ("limina.exe", "Limina CLI", "Limina 命令行工具", "limina"),
        ]
        trees = {}
        for filename, english, chinese, internal in files:
            (Path(self.temp.name) / filename).write_bytes(filename.encode())
            trees[filename.encode()] = version_tree(
                en_description=english,
                zh_description=chinese,
                internal=internal,
                filename=filename,
            )
        with mock.patch.object(
            checker, "_version_root", side_effect=lambda data: trees[data]
        ):
            result = checker.main(["check", self.temp.name])
        self.assertEqual(result, 0)


if __name__ == "__main__":
    unittest.main()
