"""Offline unit tests for `scripts/colab-test.py`."""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPT_PATH = Path(__file__).resolve().parent / "colab-test.py"


def load_module():
    spec = importlib.util.spec_from_file_location("colab_test_cli", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class TestColabTestScript(unittest.TestCase):
    def test_all_builtin_presets_produce_non_empty_steps(self) -> None:
        mod = load_module()
        for preset in ("linux-desktop", "browser", "full-matrix", "osworld"):
            apt, steps = mod.preset_commands(preset)
            self.assertGreater(len(apt), 0, preset)
            self.assertGreater(len(steps), 0, preset)
            for label, cmd in steps:
                self.assertTrue(label.strip())
                self.assertTrue(cmd.strip())

    def test_custom_preset_requires_cmd(self) -> None:
        mod = load_module()
        with self.assertRaises(ValueError):
            mod.preset_commands("custom", None)
        apt, steps = mod.preset_commands("custom", "cargo test --lib")
        self.assertIn("xvfb", apt)
        self.assertEqual(steps, [("custom", "cargo test --lib")])

    def test_full_matrix_with_browser_appends_chrome_steps(self) -> None:
        mod = load_module()
        _, without_browser = mod.preset_commands("full-matrix", with_browser=False)
        _, with_browser = mod.preset_commands("full-matrix", with_browser=True)
        labels = [label for label, _ in with_browser]
        self.assertGreater(len(with_browser), len(without_browser))
        self.assertIn("test-browser", labels)
        self.assertIn("test-browser-sessions", labels)

    def test_generate_remote_script_is_valid_python(self) -> None:
        mod = load_module()
        apt, steps = mod.preset_commands("linux-desktop")
        code = mod.generate_remote_script(apt, steps)
        compile(code, "remote_colab_script.py", "exec")
        self.assertIn("CARGO_PROFILE_DEV_DEBUG", code)
        self.assertIn("COLAB SUMMARY", code)
        self.assertIn("COLAB_RESULT_JSON=", code)

    def test_parse_colab_result_exit_code(self) -> None:
        mod = load_module()
        self.assertIsNone(mod.parse_colab_result_exit_code(["plain line"]))
        self.assertEqual(
            mod.parse_colab_result_exit_code(['COLAB_RESULT_JSON={"exit_code": 0, "failed_count": 0}\n']),
            0,
        )
        self.assertEqual(
            mod.parse_colab_result_exit_code(['COLAB_RESULT_JSON={"exit_code": 1, "failed_count": 2}\n']),
            1,
        )

    def test_build_colab_env_respects_explicit_proxy(self) -> None:
        mod = load_module()
        env = mod.build_colab_env(base_env={}, proxy="http://127.0.0.1:9999")
        self.assertEqual(env["HTTP_PROXY"], "http://127.0.0.1:9999")
        self.assertEqual(env["HTTPS_PROXY"], "http://127.0.0.1:9999")

    def test_dry_run_cli_emits_valid_json(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(SCRIPT_PATH), "--preset", "osworld", "--dry-run"],
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=True,
        )
        data = json.loads(proc.stdout)
        self.assertEqual(data["preset"], "osworld")
        self.assertFalse(data["keep"])
        self.assertGreaterEqual(len(data["steps"]), 3)

    def test_pack_repository_dirty_excludes_private_dirs(self) -> None:
        mod = load_module()
        repo_root = SCRIPT_PATH.parent.parent
        with tempfile.TemporaryDirectory() as td:
            out = Path(td) / "repo.tar.gz"
            mod.pack_repository(repo_root, out, include_dirty=True)
            with tarfile.open(out, "r:gz") as tar:
                names = tar.getnames()
            self.assertIn("Cargo.toml", names)
            self.assertIn("scripts/colab-test.py", names)
            self.assertFalse(any(n.startswith(("target/", ".git/", "harness/", ".harness/", "tmp/")) for n in names))


if __name__ == "__main__":
    unittest.main()
