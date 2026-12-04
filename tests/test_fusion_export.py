#!/usr/bin/env python3
"""Unit tests for tools/fusion_batch_export.py."""

from __future__ import annotations

import json
import py_compile
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))

import fusion_batch_export as fbe  # noqa: E402


class FusionBatchExportTests(unittest.TestCase):
    def test_stage_generates_compilable_script_and_manifest(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            scripts_dir = base / "Scripts"
            out_dir = base / "exports"
            res = fbe.stage_script(
                script_name="CuaExportTest",
                output_dir=out_dir,
                export_format="f3d",
                designs=["Venturi & needle", "tank threaded lid"],
                scripts_dir=scripts_dir,
            )
            self.assertEqual(res["status"], "staged")
            script_file = Path(res["script_file"])
            manifest_file = Path(res["manifest_file"])
            self.assertTrue(script_file.is_file())
            self.assertTrue(manifest_file.is_file())

            # Generated Fusion script must parse & compile cleanly as valid Python.
            py_compile.compile(str(script_file), doraise=True)

            manifest = json.loads(manifest_file.read_text(encoding="utf-8"))
            self.assertEqual(manifest["autodeskProduct"], "Fusion360")
            self.assertEqual(manifest["type"], "script")
            self.assertFalse(manifest["runOnStartup"])

    def test_stage_supports_recent_count_and_step_format(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            res = fbe.stage_script(
                script_name="CuaRecentStep",
                output_dir=base / "step-out",
                export_format="step",
                recent=5,
                scripts_dir=base / "Scripts",
            )
            script_text = Path(res["script_file"]).read_text(encoding="utf-8")
            self.assertIn('"export_format": "step"', script_text)
            self.assertIn('"recent": 5', script_text)
            py_compile.compile(res["script_file"], doraise=True)

    def test_verify_validates_report_and_disk_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp)
            f1 = out_dir / "part_a.f3d"
            f2 = out_dir / "part_b.f3d"
            f1.write_bytes(b"PK\x03\x04" + b"x" * 2048)
            f2.write_bytes(b"PK\x03\x04" + b"y" * 2048)
            report = {
                "status": "ok",
                "format": "f3d",
                "exported": [
                    {"name": "part_a", "path": str(f1), "bytes": f1.stat().st_size},
                    {"name": "part_b", "path": str(f2), "bytes": f2.stat().st_size},
                ],
                "errors": [],
            }
            (out_dir / "export_report.json").write_text(json.dumps(report), encoding="utf-8")

            ok = fbe.verify_exports(output_dir=out_dir, expected_format="f3d", expect_count=2)
            self.assertEqual(ok["status"], "ok")
            self.assertEqual(ok["count"], 2)

            # Truncating a file on disk must fail independent verification.
            f2.write_bytes(b"tiny")
            bad = fbe.verify_exports(output_dir=out_dir, expected_format="f3d", expect_count=2)
            self.assertEqual(bad["status"], "fail")
            self.assertTrue(any("too small" in msg for msg in bad["failures"]))

    def test_clean_removes_staged_script_and_blocks_traversal(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            scripts_dir = base / "Scripts"
            fbe.stage_script(
                script_name="CuaTempClean",
                output_dir=base / "out",
                recent=2,
                scripts_dir=scripts_dir,
            )
            self.assertTrue((scripts_dir / "CuaTempClean").is_dir())
            removed = fbe.clean_script(script_name="CuaTempClean", scripts_dir=scripts_dir)
            self.assertEqual(removed["status"], "removed")
            self.assertFalse((scripts_dir / "CuaTempClean").exists())

            with self.assertRaises(ValueError):
                fbe.clean_script(script_name="../escape", scripts_dir=scripts_dir)


if __name__ == "__main__":
    unittest.main(verbosity=2)
