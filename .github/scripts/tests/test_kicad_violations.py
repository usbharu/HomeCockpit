import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "violations", Path(__file__).resolve().parents[1] / "render-kicad-violations.py",
)
violations = importlib.util.module_from_spec(spec)
spec.loader.exec_module(violations)


MINIMAL_SVG = (
    '<svg xmlns="http://www.w3.org/2000/svg" width="100mm" height="100mm" '
    'viewBox="0 0 100 100"><rect x="0" y="0" width="100" height="100" /></svg>\n'
)


class EscapingTests(unittest.TestCase):
    def test_markdown_cell_escapes_table_html_markdown_and_mentions(self):
        value = (
            '<img src=x onerror=alert(1)> @octocat **bold** `code` '
            "[link](https://example.com) a|b\nnext line"
        )
        cell = violations.markdown_cell(value)
        self.assertNotIn("<img", cell)
        self.assertIn("&lt;img", cell)
        self.assertNotIn("@octocat", cell)
        self.assertIn("&#64;octocat", cell)
        self.assertIn("\\|", cell)
        self.assertNotIn("|", cell.replace("\\|", ""))
        self.assertNotIn("**bold**", cell)
        self.assertIn("\\*\\*bold\\*\\*", cell)
        self.assertNotIn("`code`", cell)
        self.assertIn("\\`code\\`", cell)
        self.assertNotIn("[link](https://example.com)", cell)
        self.assertNotIn("\n", cell)

    def test_markdown_cell_escapes_ampersands_and_quotes(self):
        cell = violations.markdown_cell('a & "b"')
        self.assertEqual(cell, "a &amp; &quot;b&quot;")


class CollectionTests(unittest.TestCase):
    def test_collect_json_violations_keeps_error_records_only(self):
        report = {
            "coordinate_units": "mm",
            "violations": [
                {
                    "type": "clearance",
                    "description": "Clearance  < 0.2 mm",
                    "severity": "error",
                    "items": [
                        {"pos": {"x": 1.5, "y": 2.5}},
                        {"pos": {"x": "bad", "y": 3}},
                    ],
                },
                {
                    "type": "silk",
                    "description": "Silkscreen overlap",
                    "severity": "warning",
                    "items": [{"pos": {"x": 4, "y": 5}}],
                },
                {
                    "type": "excluded_rule",
                    "description": "Excluded",
                    "severity": "error",
                    "excluded": True,
                    "items": [{"pos": {"x": 6, "y": 7}}],
                },
            ],
            "unconnected_items": [
                {
                    "type": "unconnected_items",
                    "description": "Unconnected",
                    "severity": "error",
                    "items": [{"pos": {"x": 8, "y": 9}}],
                }
            ],
            "schematic_parity": [],
        }
        records = violations.collect_json_violations(report, "pcb")
        self.assertEqual([record["section"] for record in records], ["violations", "unconnected_items"])
        self.assertEqual(records[0]["description"], "Clearance < 0.2 mm")
        self.assertEqual(records[0]["points"], [(1.5, 2.5)])
        self.assertEqual(records[1]["points"], [(8.0, 9.0)])

    def test_collect_json_violations_reads_schematic_sheets(self):
        report = {
            "sheets": [
                {
                    "path": "/",
                    "violations": [
                        {
                            "type": "pin_not_connected",
                            "description": "Pin not connected",
                            "severity": "error",
                            "items": [{"pos": {"x": 10, "y": 20}}],
                        }
                    ],
                }
            ]
        }
        records = violations.collect_json_violations(report, "sch")
        self.assertEqual(len(records), 1)
        self.assertEqual(records[0]["section"], "sheet /")
        self.assertEqual(records[0]["points"], [(10.0, 20.0)])

    def test_collect_violations_prefers_matching_text_report(self):
        text = (
            "[pin_not_connected]: Pin not connected\n"
            "    @(10.0000 mm, 20.0000 mm): symbol\n"
            "    ; error\n"
            "[other]: Other warning\n"
            "    @(30.0000 mm, 40.0000 mm): symbol\n"
            "    ; warning\n"
        )
        report = {
            "violations": [
                {
                    "type": "pin_not_connected",
                    "description": "Pin not connected",
                    "severity": "error",
                    "items": [{"pos": {"x": 999, "y": 888}}],
                }
            ]
        }
        records = violations.collect_violations(report, "pcb", text)
        self.assertEqual([(record["type"], record["points"]) for record in records],
                         [("pin_not_connected", [(10.0, 20.0)])])


class ReportTests(unittest.TestCase):
    def test_write_summary_escapes_untrusted_report_text(self):
        with tempfile.TemporaryDirectory() as temporary:
            summary = Path(temporary) / "summary.md"
            records = [
                {
                    "section": "sheet /",
                    "type": "pin_not_connected",
                    "description": '<script>alert("x")</script> @team | col',
                    "points": [(10.0, 20.0)],
                }
            ]
            violations.write_summary(
                summary,
                "button-panel-erc",
                "sch",
                {"coordinate_units": "mm"},
                records,
            )
            text = summary.read_text(encoding="utf-8")
        self.assertIn("## KiCad ERC: button-panel-erc", text)
        self.assertIn("Found **1 error-level ERC violation(s)**", text)
        self.assertIn("&lt;script&gt;", text)
        self.assertNotIn("<script>", text)
        self.assertIn("&#64;team", text)
        self.assertNotIn("@team", text)
        self.assertIn("\\|", text)
        self.assertIn("sheet /: pin_not_connected", text.replace("\\", ""))

    def test_main_writes_annotated_svg_and_escaped_summary(self):
        report = {
            "coordinate_units": "mm",
            "violations": [
                {
                    "type": "clearance",
                    "description": '<b>bad</b> @user a|b',
                    "severity": "error",
                    "items": [{"pos": {"x": 10, "y": 20}}],
                }
            ],
        }
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            svg = root / "base.svg"
            report_path = root / "report.json"
            output = root / "out" / "annotated.svg"
            summary = root / "out" / "summary.md"
            svg.write_text(MINIMAL_SVG, encoding="utf-8")
            report_path.write_text(json.dumps(report), encoding="utf-8")
            argv = [
                "render-kicad-violations.py",
                "--kind", "pcb",
                "--svg", str(svg),
                "--report", str(report_path),
                "--output", str(output),
                "--summary", str(summary),
                "--title", "button-panel-drc",
            ]
            with patch.object(sys, "argv", argv):
                self.assertEqual(violations.main(), 0)
            annotated = output.read_text(encoding="utf-8")
            summary_text = summary.read_text(encoding="utf-8")
        self.assertIn('id="ci-kicad-violations"', annotated)
        self.assertIn("&lt;b&gt;bad&lt;/b&gt;", annotated)
        self.assertIn("KiCad DRC: 1 error-level violation(s)", annotated)
        self.assertIn("## KiCad DRC: button-panel-drc", summary_text)
        self.assertIn("&lt;b&gt;bad&lt;/b&gt;", summary_text)
        self.assertIn("&#64;user", summary_text)
        self.assertNotIn("@user", summary_text)
        self.assertNotIn("<b>", summary_text)

    def test_main_reports_invalid_svg(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            svg = root / "base.svg"
            report_path = root / "report.json"
            svg.write_text("not svg", encoding="utf-8")
            report_path.write_text(json.dumps({"violations": []}), encoding="utf-8")
            argv = [
                "render-kicad-violations.py",
                "--kind", "sch",
                "--svg", str(svg),
                "--report", str(report_path),
                "--output", str(root / "out.svg"),
                "--summary", str(root / "summary.md"),
                "--title", "main-board-erc",
            ]
            with patch.object(sys, "argv", argv), patch("sys.stderr"):
                self.assertEqual(violations.main(), 1)


if __name__ == "__main__":
    unittest.main()
