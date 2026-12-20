#!/usr/bin/env python3
"""Fixture tests for tools/arch_report.py. Standard library only.

Run with: python3 tools/test_arch_report.py
"""

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import arch_report


SAMPLE = '''\
#![allow(dead_code)]
struct Sample {
    a: u8,
    #[serde(default)] pub b: u32,
    #[cfg(feature = "x")] #[allow(dead_code)] c: u64,
    pub(crate) d: Vec<u8>,
    e: HashMap<String, u8>,
}
impl Sample {
    #[inline] fn one(&self) {}
    async fn two() {}
    fn three(&self) {
        fn nested() {}
    }
}
#[allow(dead_code, unused)]
fn alpha() {
    let text = "fn fake() { }";
    // fn hidden() {}
    /* struct Hidden { x: u8 } */
    println!("{text}");
}
#[allow(clippy::too_many_arguments, dead_code)]
fn beta() {}
#[allow(unused, clippy::too_many_arguments)]
fn gamma() {}
'''


def analyze_source(source, extra_files=None):
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        target = root / "crates" / "demo" / "src" / "lib.rs"
        target.parent.mkdir(parents=True)
        target.write_text(source, encoding="utf-8")
        for name, text in (extra_files or {}).items():
            path = root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text, encoding="utf-8")
        return arch_report.analyze(root)


def write_budget(directory, metrics):
    path = Path(directory) / "budget.json"
    path.write_text(json.dumps({"version": 1, "metrics": metrics}), encoding="utf-8")
    return path


def required_budget(value=10**9):
    return {metric: value for metric in arch_report.REQUIRED_METRICS}


class StructureTests(unittest.TestCase):
    def setUp(self):
        self.data = analyze_source(SAMPLE)

    def test_inline_field_attributes_and_multiple_fields(self):
        sample = next(item for item in self.data["structs"] if item.name == "Sample")
        self.assertEqual(sample.fields, 5)

    def test_multiple_fields_on_one_line(self):
        data = analyze_source("struct Inline { a: u8, b: u8 }\n")
        fields = {item.name: item.fields for item in data["structs"]}
        self.assertEqual(fields, {"Inline": 2})

    def test_nested_block_comments_are_masked(self):
        source = "/* outer /* inner */ struct Hidden { x: u8 } */\nfn visible() {}\n"
        data = analyze_source(source)
        self.assertEqual([item.name for item in data["functions"]], ["visible"])
        self.assertEqual(data["structs"], [])

    def test_multiline_combined_allow_list(self):
        source = (
            "#[allow(\n"
            "    dead_code,\n"
            "    clippy::too_many_arguments,\n"
            ")]\n"
            "fn multiline() {}\n"
        )
        data = analyze_source(source)
        self.assertEqual((data["too_many_arguments"], data["dead_code"]), (1, 1))

    def test_tuple_and_unit_struct_fields(self):
        data = analyze_source("struct Tuple(u8, Vec<u8>);\nstruct Unit;\nstruct Trailing(u8,);\n")
        fields = {item.name: item.fields for item in data["structs"]}
        self.assertEqual(fields, {"Tuple": 2, "Unit": 0, "Trailing": 1})

    def test_combined_allow_lists_and_inner_attribute(self):
        self.assertEqual(self.data["too_many_arguments"], 2)
        self.assertEqual(self.data["dead_code"], 4)

    def test_comments_and_strings_are_ignored(self):
        names = {item.name for item in self.data["functions"]}
        self.assertTrue({"alpha", "beta", "gamma"} <= names)
        self.assertNotIn("fake", names)
        self.assertNotIn("hidden", names)
        self.assertNotIn("Hidden", {item.name for item in self.data["structs"]})

    def test_impl_methods_ignore_nested_functions(self):
        self.assertEqual(self.data["metrics"]["impl_methods:Sample"], 3)

    def test_method_sharing_line_with_attribute_is_counted(self):
        data = analyze_source("impl Pair {\n    #[inline] fn one() {}\n    fn two() {}\n}\n")
        self.assertEqual(data["metrics"]["impl_methods:Pair"], 2)

    def test_function_span_covers_signature_through_closing_brace(self):
        data = analyze_source("fn outer() -> u8 {\n    let _ = \"{\";\n    1\n}\n")
        outer = next(item for item in data["functions"] if item.name == "outer")
        self.assertEqual((outer.line, outer.lines), (1, 4))
        self.assertEqual(data["metrics"]["function_lines:outer"], 4)


class TestModuleTests(unittest.TestCase):
    def test_standalone_test_modules_are_excluded_and_merged(self):
        source = (
            "fn production() {}\n"
            "\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    fn test_one() {}\n"
            "}\n"
            "\n"
            "#[cfg(test)]\n"
            "mod more_tests {\n"
            "    fn test_two() {}\n"
            "}\n"
        )
        data = analyze_source(source)
        first_attribute = source.index("#[cfg(test)]")
        expected = source.count("\n", 0, first_attribute)
        self.assertEqual(data["files"][0].lines, expected)
        self.assertEqual({item.name for item in data["functions"]}, {"production"})

    def test_test_only_field_does_not_start_an_excluded_region(self):
        source = "struct Settings {\n    #[cfg(test)]\n    probe: u8,\n    value: u8,\n}\n"
        data = analyze_source(source)
        settings = next(item for item in data["structs"] if item.name == "Settings")
        self.assertEqual(settings.fields, 2)
        self.assertEqual(data["files"][0].lines, 5)


class CombinedCfgModuleTests(unittest.TestCase):
    def test_combined_cfg_test_modules_are_excluded(self):
        source = (
            "fn production() {}\n"
            "#[cfg(all(test, unix))]\n"
            "mod tests {\n"
            "    struct Hidden { value: u8 }\n"
            "    fn helper() {}\n"
            "}\n"
            "fn after() {}\n"
            "#[cfg(any(all(test, unix), all(test, windows)))]\n"
            "mod platform_tests {\n"
            "    fn nested_helper() {}\n"
            "}\n"
            "#[cfg(all(test, feature = \"test-support\"))]\n"
            "mod feature_tests {\n"
            "    fn feature_helper() {}\n"
            "}\n"
        )
        data = analyze_source(source)
        self.assertEqual({item.name for item in data["functions"]}, {"production", "after"})
        self.assertEqual(data["structs"], [])
        self.assertEqual(data["files"][0].lines, 2)

    def test_nested_combined_cfg_module_is_excluded(self):
        source = (
            "mod outer {\n"
            "    #[cfg(all(test, windows))]\n"
            "    mod tests {\n"
            "        fn hidden() {}\n"
            "    }\n"
            "    fn visible() {}\n"
            "}\n"
        )
        data = analyze_source(source)
        self.assertEqual({item.name for item in data["functions"]}, {"visible"})
        self.assertEqual(data["files"][0].lines, 3)

    def test_non_test_only_cfg_modules_stay_production(self):
        source = (
            "#[cfg(any(test, feature = \"test-support\"))]\n"
            "mod support {\n"
            "    fn visible() {}\n"
            "}\n"
            "#[cfg(not(test))]\n"
            "mod production_only {\n"
            "    fn always() {}\n"
            "}\n"
        )
        data = analyze_source(source)
        self.assertEqual({item.name for item in data["functions"]}, {"visible", "always"})
        self.assertEqual(data["files"][0].lines, 8)


class AllowTests(unittest.TestCase):
    def test_file_level_inner_allow_is_counted(self):
        source = (
            "#![allow(dead_code, clippy::too_many_arguments)]\n"
            "#![allow(\n"
            "    dead_code,\n"
            ")]\n"
            "fn f() {}\n"
        )
        data = analyze_source(source)
        self.assertEqual((data["too_many_arguments"], data["dead_code"]), (1, 2))

    def test_allow_text_in_strings_and_comments_is_ignored(self):
        source = (
            "#![allow(dead_code)]\n"
            "const INNER: &str = \"#![allow(dead_code, clippy::too_many_arguments)]\";\n"
            "const OUTER: &str = \"#[allow(dead_code, clippy::too_many_arguments)]\";\n"
            "// #![allow(dead_code, clippy::too_many_arguments)]\n"
            "/* #![allow(clippy::too_many_arguments)] */\n"
            "fn f() {}\n"
        )
        data = analyze_source(source)
        self.assertEqual((data["too_many_arguments"], data["dead_code"]), (0, 1))

    def test_test_module_allows_are_excluded(self):
        source = (
            "#![allow(dead_code)]\n"
            "fn production() {}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    #![allow(dead_code)]\n"
            "    #[allow(clippy::too_many_arguments, dead_code)]\n"
            "    fn helper(a: u8, b: u8) {}\n"
            "}\n"
        )
        data = analyze_source(source)
        self.assertEqual((data["too_many_arguments"], data["dead_code"]), (0, 1))


class MetricTests(unittest.TestCase):
    def test_duplicate_names_are_ambiguous_not_guessed(self):
        data = analyze_source("fn dup() {}\nmod nested {\n    fn dup() {}\n}\n")
        self.assertIn("function_lines:dup", data["ambiguous"])
        self.assertNotIn("function_lines:dup", data["metrics"])

    def test_required_metrics_are_enforced_by_load_budget(self):
        with tempfile.TemporaryDirectory() as temporary:
            complete = required_budget(1)
            self.assertEqual(arch_report.load_budget(write_budget(temporary, complete)), complete)
            incomplete = dict(complete)
            del incomplete["allow_dead_code"]
            with self.assertRaises(arch_report.ReportError) as raised:
                arch_report.load_budget(write_budget(temporary, incomplete))
            self.assertIn("allow_dead_code", str(raised.exception))

    def test_new_ratchet_metrics_are_required(self):
        for metric in ("function_lines_max", "runtime_production_lines",
                       "lock_expects", "unbounded_channels"):
            with self.subTest(metric=metric), \
                    tempfile.TemporaryDirectory() as temporary:
                budget = required_budget(1)
                del budget[metric]
                with self.assertRaises(arch_report.ReportError) as raised:
                    arch_report.load_budget(write_budget(temporary, budget))
                self.assertIn(metric, str(raised.exception))

    def test_helper_loop_is_not_a_required_metric(self):
        self.assertNotIn("function_lines:helper_loop", arch_report.REQUIRED_METRICS)
        self.assertIn("function_lines_max", arch_report.REQUIRED_METRICS)
        self.assertIn("runtime_production_lines", arch_report.REQUIRED_METRICS)

    def test_longest_function_ignores_test_modules(self):
        source = (
            "fn short() {}\n"
            "fn long() {\n"
            "    let _ = 1;\n"
            "    let _ = 2;\n"
            "}\n"
            "#[cfg(all(test, unix))]\n"
            "mod tests {\n"
            "    fn huge() {\n"
            + "        let _ = 1;\n" * 8
            + "    }\n"
            "}\n"
        )
        data = analyze_source(source)
        self.assertEqual(data["metrics"]["function_lines_max"], 4)

    def test_runtime_production_lines_aggregate(self):
        data = analyze_source("fn base() {}\n", extra_files={
            "crates/limina-node/src/runtime/one.rs": "fn one() {}\n",
            "crates/limina-node/src/runtime/nested/two.rs":
                "#[cfg(all(test, unix))]\n"
                "mod tests {\n"
                "    fn hidden() {}\n"
                "}\n"
                "fn two() {}\n",
            "crates/limina-node/src/runtime.rs": "fn outside() {}\n",
        })
        self.assertEqual(data["metrics"]["runtime_production_lines"], 2)

    def test_lock_expect_and_unbounded_channel_counts(self):
        source = (
            "fn production() {\n"
            "    let _ = state.lock().expect(\"state\");\n"
            "    let _ = channel::unbounded_channel();\n"
            "    let text = \".lock().expect( unbounded_channel\";\n"
            "    // .lock().expect( unbounded_channel\n"
            "    /* .lock().expect( unbounded_channel */\n"
            "}\n"
            "#[cfg(all(test, unix))]\n"
            "mod tests {\n"
            "    fn setup() {\n"
            "        state.lock().expect(\"test\");\n"
            "        let _ = channel::unbounded_channel();\n"
            "    }\n"
            "}\n"
        )
        data = analyze_source(source)
        self.assertEqual(data["metrics"]["lock_expects"], 1)
        self.assertEqual(data["metrics"]["unbounded_channels"], 1)

    def test_multiline_lock_expect_counts_outside_test_modules(self):
        source = (
            "fn production() {\n"
            "    let _ = state.lock()\n"
            "        .expect(\"state\");\n"
            "    let _ = state.lock()   .expect(\"spaced\");\n"
            "    let _ = state.lock() // comment\n"
            "        .expect(\"commented\");\n"
            "    let text = \".lock()\\n.expect(\";\n"
            "    // .lock()\n"
            "    // .expect(\"comment\")\n"
            "}\n"
            "#[cfg(test)]\n"
            "mod tests {\n"
            "    fn setup() {\n"
            "        state.lock()\n"
            "            .expect(\"test\");\n"
            "    }\n"
            "}\n"
        )
        data = analyze_source(source)
        self.assertEqual(data["metrics"]["lock_expects"], 3)

    def test_check_exit_codes(self):
        budget = required_budget(10)
        metrics = dict(budget)
        self.assertEqual(arch_report.check_budget(budget, metrics, {})[2], 0)
        metrics[arch_report.REQUIRED_METRICS[0]] = 11
        self.assertEqual(arch_report.check_budget(budget, metrics, {})[2], 1)
        del metrics[arch_report.REQUIRED_METRICS[1]]
        self.assertEqual(arch_report.check_budget(budget, metrics, {})[2], 2)
        metrics = dict(budget)
        metrics[arch_report.REQUIRED_METRICS[0]] = 11
        ambiguous = {arch_report.REQUIRED_METRICS[1]: ["a.rs:1"]}
        self.assertEqual(arch_report.check_budget(budget, metrics, ambiguous)[2], 2)


class MainTests(unittest.TestCase):
    def run_main(self, budget):
        with tempfile.TemporaryDirectory() as temporary:
            path = write_budget(temporary, budget)
            output = io.StringIO()
            with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                return arch_report.main(["--check", "--budget", str(path)]), output.getvalue()

    def test_main_exit_codes(self):
        code, output = self.run_main(required_budget())
        self.assertEqual(code, 0, output)
        budget = required_budget()
        budget[arch_report.REQUIRED_METRICS[0]] = 0
        code, output = self.run_main(budget)
        self.assertEqual(code, 1, output)
        self.assertIn("exceeds budget", output)

    def test_check_json_payload(self):
        with tempfile.TemporaryDirectory() as temporary:
            budget = required_budget()
            path = write_budget(temporary, budget)
            output = io.StringIO()
            with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                code = arch_report.main(["--check", "--json", "--budget", str(path)])
            payload = json.loads(output.getvalue())
        self.assertEqual(code, 0, payload)
        self.assertTrue(payload["passed"])
        self.assertEqual(len(payload["results"]), len(arch_report.REQUIRED_METRICS))
        self.assertEqual(payload["errors"], [])
        self.assertTrue(payload["budget"].endswith("budget.json"))

    def test_check_json_reports_exceeded(self):
        budget = required_budget()
        budget[arch_report.REQUIRED_METRICS[0]] = 0
        with tempfile.TemporaryDirectory() as temporary:
            path = write_budget(temporary, budget)
            output = io.StringIO()
            with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                code = arch_report.main(["--check", "--json", "--budget", str(path)])
            payload = json.loads(output.getvalue())
        self.assertEqual(code, 1, payload)
        self.assertFalse(payload["passed"])
        self.assertIn("exceeded", {item["status"] for item in payload["results"]})
        self.assertTrue(any("exceeds budget" in error for error in payload["errors"]))

    def test_main_missing_required_metric_is_input_error(self):
        budget = required_budget()
        del budget["allow_dead_code"]
        code, output = self.run_main(budget)
        self.assertEqual(code, 2, output)
        self.assertIn("missing required metric", output)


if __name__ == "__main__":
    unittest.main(verbosity=2)
