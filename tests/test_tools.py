#!/usr/bin/env python3
"""Unit tests for portable runtime resolvers and pixel_act refusal handling."""

from __future__ import annotations

import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]


def _import_tool(module_name: str) -> object:
    tools_dir = str(ROOT / "tools")
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    return __import__(module_name)


class ResolverTests(unittest.TestCase):
    def test_resolve_driver_explicit_and_env(self) -> None:
        resolve = _import_tool("resolve")
        with tempfile.TemporaryDirectory() as td:
            exe = Path(td) / "cua-driver.exe"
            exe.write_bytes(b"stub")
            self.assertEqual(resolve.resolve_driver(str(exe)), str(exe))

            with mock.patch.dict(os.environ, {"CUA_DRIVER": str(exe)}, clear=False):
                self.assertEqual(resolve.resolve_driver(), str(exe))

            with self.assertRaises(FileNotFoundError):
                resolve.resolve_driver(str(Path(td) / "missing.exe"))

    def test_resolve_agent_browser_cmd_variants(self) -> None:
        resolve = _import_tool("resolve")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            exe = root / "agent-browser.exe"
            exe.write_bytes(b"stub")
            self.assertEqual(resolve.resolve_agent_browser_cmd(str(exe)), [str(exe)])

            js = root / "node_modules" / "agent-browser" / "bin" / "agent-browser.js"
            js.parent.mkdir(parents=True, exist_ok=True)
            js.write_text("// stub", encoding="utf-8")
            with mock.patch("shutil.which", side_effect=lambda name: "/usr/bin/node" if name == "node" else None):
                self.assertEqual(resolve.resolve_agent_browser_cmd(str(js)), ["/usr/bin/node", str(js)])
                with mock.patch.dict(os.environ, {"CUA_AGENT_BROWSER": ""}, clear=False):
                    self.assertEqual(resolve.resolve_agent_browser_cmd(node_root=str(root)), ["/usr/bin/node", str(js)])

            with mock.patch.dict(os.environ, {"CUA_AGENT_BROWSER": str(exe)}, clear=False):
                self.assertEqual(resolve.resolve_agent_browser_cmd(), [str(exe)])

    def test_resolve_vlm_files_explicit_and_models_dir(self) -> None:
        resolve = _import_tool("resolve")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            m = root / "Holo1.5-3B-GGUF" / "Holo1.5-3B.Q4_K_M.gguf"
            p = root / "Holo1.5-3B-GGUF" / "Holo1.5-3B.mmproj-Q8_0.gguf"
            m.parent.mkdir(parents=True, exist_ok=True)
            m.write_bytes(b"m")
            p.write_bytes(b"p")

            self.assertEqual(resolve.resolve_vlm_files("holo", model_path=str(m), mmproj_path=str(p)), (str(m), str(p)))
            with mock.patch.dict(os.environ, {"CUA_MODELS_DIR": str(root)}, clear=False):
                self.assertEqual(resolve.resolve_vlm_files("holo"), (str(m), str(p)))
            with self.assertRaises(ValueError):
                resolve.resolve_vlm_files("unknown-model", models_dir=str(root))

    def test_resolve_cua_s1(self) -> None:
        resolve = _import_tool("resolve")
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            ckpt = root / "cua-s1-forms" / "cua-s1-forms.safetensors"
            ckpt.parent.mkdir(parents=True, exist_ok=True)
            ckpt.write_bytes(b"ckpt")
            src = root / "src"
            src.mkdir()

            got_src, got_ckpt = resolve.resolve_cua_s1(str(src), str(ckpt))
            self.assertEqual(got_src, str(src.resolve()))
            self.assertEqual(got_ckpt, str(ckpt))

            with mock.patch.dict(
                os.environ,
                {"CUA_MODELS_DIR": str(root), "CUA_S1_CHECKPOINT": "", "CUA_S1_SRC": ""},
                clear=False,
            ):
                got_src, got_ckpt = resolve.resolve_cua_s1()
                self.assertIsNone(got_src)
                self.assertEqual(got_ckpt, str(ckpt))


class PixelActTests(unittest.TestCase):
    def test_is_background_unavailable_detection(self) -> None:
        pixel_act = _import_tool("pixel_act")
        self.assertTrue(
            pixel_act.is_background_unavailable(
                {"isError": True, "structuredContent": {"refusal": {"code": "background_unavailable"}}}
            )
        )
        self.assertTrue(
            pixel_act.is_background_unavailable(
                {"isError": True, "structuredContent": {"code": "background_unavailable"}}
            )
        )
        self.assertTrue(
            pixel_act.is_background_unavailable(
                {"isError": True, "content": [{"type": "text", "text": "refused: background_unavailable"}]}
            )
        )
        self.assertFalse(
            pixel_act.is_background_unavailable(
                {"isError": True, "structuredContent": {"refusal": {"code": "stale_revision"}}}
            )
        )


class DrawingPrimitiveTests(unittest.TestCase):
    def test_cat_face_matches_driver_stroke_contract(self) -> None:
        drawing = _import_tool("drawing_primitives")
        strokes = drawing.cat_face(700, 500, 180)
        self.assertEqual(len(strokes), 14)
        drawing.validate_strokes(strokes)
        self.assertLessEqual(sum(len(stroke) for stroke in strokes), 256)
        self.assertTrue(all(2 <= len(stroke) <= 64 for stroke in strokes))

    def test_validate_strokes_rejects_connector_contract_violations(self) -> None:
        drawing = _import_tool("drawing_primitives")
        with self.assertRaises(ValueError):
            drawing.validate_strokes([])
        with self.assertRaises(ValueError):
            drawing.validate_strokes([[{"x": 1, "y": 1}]])
        with self.assertRaises(ValueError):
            drawing.validate_strokes([[{"x": 1, "y": 1, "z": 2}, {"x": 2, "y": 2}]])


    def test_bezier_flattens_curve_within_driver_contract(self) -> None:
        drawing = _import_tool("drawing_primitives")
        stroke = drawing.bezier([(100, 200), (150, 100), (250, 100), (300, 200)], segments=24)
        self.assertEqual(len(stroke), 25)
        drawing.validate_strokes([stroke])
        self.assertEqual(stroke[0], {"x": 100.0, "y": 200.0})
        self.assertEqual(stroke[-1], {"x": 300.0, "y": 200.0})
        midpoint = stroke[12]
        self.assertLess(midpoint["y"], 165.0)
        with self.assertRaises(ValueError):
            drawing.bezier([(0, 0), (1, 1)])
        with self.assertRaises(ValueError):
            drawing.bezier([(0, 0), (20, 0), (40, 0)], segments=64)

    def test_best_penlift_probe_avoids_legitimate_cat_ink(self) -> None:
        drawing = _import_tool("drawing_primitives")
        probe = drawing.best_penlift_probe(drawing.cat_face(700, 500, 180))
        self.assertGreaterEqual(float(probe["clearance"]), 20.0)
        self.assertEqual(probe["between"], [2, 3])



if __name__ == "__main__":
    unittest.main(verbosity=2)
