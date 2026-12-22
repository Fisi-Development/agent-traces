import contextlib
import io
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from scripts import preflight_windows_cross as preflight


class WindowsCrossPreflightTests(unittest.TestCase):
    def setUp(self):
        self.checkout = Path(self.enterContext(tempfile.TemporaryDirectory()))
        (self.checkout / "rust-toolchain.toml").write_text(
            '[toolchain]\nchannel = "1.90.0"\n', encoding="utf-8"
        )
        self.enterContext(patch.object(preflight, "CHECKOUT", self.checkout))
        self.rustup = self.enterContext(patch.object(preflight.subprocess, "run"))
        self.which = self.enterContext(patch.object(preflight.shutil, "which"))
        self.which.return_value = "/opt/homebrew/opt/llvm/bin/llvm-lib"
        self.stderr = self.enterContext(contextlib.redirect_stderr(io.StringIO()))

    def test_target_installed_only_in_default_toolchain_fails(self):
        def list_targets(args, **_kwargs):
            targets = "aarch64-apple-darwin\n"
            if args[-2:] != ["--toolchain", "1.90.0"]:
                targets += "x86_64-pc-windows-msvc\n"
            return subprocess.CompletedProcess(args, 0, stdout=targets)

        self.rustup.side_effect = list_targets

        self.assertEqual(preflight.main(), 1)
        self.assertIn(
            "rustup target add x86_64-pc-windows-msvc --toolchain 1.90.0",
            self.stderr.getvalue(),
        )
        self.rustup.assert_called_once_with(
            ["rustup", "target", "list", "--installed", "--toolchain", "1.90.0"],
            cwd=self.checkout,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=True,
        )

    def test_missing_llvm_lib_fails(self):
        self.rustup.return_value = subprocess.CompletedProcess(
            [], 0, stdout="x86_64-pc-windows-msvc\n"
        )
        self.which.return_value = None

        self.assertEqual(preflight.main(), 1)
        self.which.assert_called_once_with("llvm-lib")
        self.assertIn("llvm-lib is missing from PATH", self.stderr.getvalue())
        self.assertIn("brew install llvm lld", self.stderr.getvalue())
        self.assertIn("$(brew --prefix llvm)/bin:$(brew --prefix lld)/bin", self.stderr.getvalue())

    def test_both_prerequisites_present_passes(self):
        self.rustup.return_value = subprocess.CompletedProcess(
            [], 0, stdout="aarch64-apple-darwin\nx86_64-pc-windows-msvc\n"
        )

        self.assertEqual(preflight.main(), 0)
        self.assertEqual(self.stderr.getvalue(), "")
