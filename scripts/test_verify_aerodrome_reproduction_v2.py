#!/usr/bin/env python3
"""Regression tests for verify_aerodrome_reproduction_v2.py under normal Python AND `python -O`."""
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERIFIER = ROOT / "scripts/verify_aerodrome_reproduction_v2.py"


def copy_inputs(dst: Path) -> None:
    (dst / "reports/archive").mkdir(parents=True, exist_ok=True)
    for rel in [
        "reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json",
        "reports/phase_0_8_0_2_6_7_reproducible_build_audit.json",
        "reports/archive/sourcify_v2_aerodrome_v2_8453_0xa4e46b4f.json",
        "reports/archive/std_json_aerodrome_v2_0_8_19.json",
        "reports/archive/sourcify_v2_aerodrome_cl_8453_0xec8e5342.json",
        "reports/archive/std_json_aerodrome_cl_0_7_6.json",
    ]:
        shutil.copy2(ROOT / rel, dst / rel)


def run_cli(root: Path, optimize: bool, svm: Path | None = None) -> subprocess.CompletedProcess:
    cmd = [sys.executable]
    if optimize:
        cmd.append("-O")
    cmd.extend([str(VERIFIER), "--root", str(root), "--output", str(root / "out.json")])
    if svm is not None:
        cmd.extend(["--svm", str(svm)])
    return subprocess.run(cmd, text=True, capture_output=True, timeout=120)


class TestHardenedVerifier(unittest.TestCase):
    def test_valid_run_passes_normal_and_optimized(self):
        for opt in (False, True):
            with tempfile.TemporaryDirectory() as td:
                dst = Path(td)
                copy_inputs(dst)
                res = run_cli(dst, optimize=opt)
                self.assertEqual(res.returncode, 0, msg=f"opt={opt} stderr={res.stderr}")
                audit = json.loads((dst / "out.json").read_text(encoding="utf-8"))
                self.assertEqual(audit["python_optimize_flag"], 1 if opt else 0)
                self.assertEqual(len(audit["all_6_historical_getcode_checks"]), 6)
                self.assertEqual(audit["overall_status"], "LOCAL_REPRODUCTION_VERIFIED")

    def test_corrupted_archive_fails_closed_even_under_optimize(self):
        with tempfile.TemporaryDirectory() as td:
            dst = Path(td)
            copy_inputs(dst)
            p = dst / "reports/archive/std_json_aerodrome_v2_0_8_19.json"
            p.write_bytes(p.read_bytes() + b" ")
            res = run_cli(dst, optimize=True)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("SHA-256 mismatch", res.stderr)

    def test_missing_rpc_response_fails_closed_under_optimize(self):
        with tempfile.TemporaryDirectory() as td:
            dst = Path(td)
            copy_inputs(dst)
            ev_p = dst / "reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json"
            ev = json.loads(ev_p.read_text(encoding="utf-8"))
            ev["raw_calls"] = [c for c in ev["raw_calls"] if c["label"] != "AerodromeV2_early_window_minus_2000_impl_getCode"]
            ev_p.write_text(json.dumps(ev), encoding="utf-8")
            res = run_cli(dst, optimize=True)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("Expected 6 eth_getCode responses", res.stderr)

    def test_altered_bytecode_fails_closed_under_optimize(self):
        with tempfile.TemporaryDirectory() as td:
            dst = Path(td)
            copy_inputs(dst)
            ev_p = dst / "reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json"
            ev = json.loads(ev_p.read_text(encoding="utf-8"))
            for c in ev["raw_calls"]:
                if c["label"] == "AerodromeCL_early_window_minus_2000_impl_getCode":
                    b = bytearray.fromhex(c["response"]["result"][2:])
                    b[10] ^= 0xFF
                    c["response"]["result"] = "0x" + b.hex()
                    break
            ev_p.write_text(json.dumps(ev), encoding="utf-8")
            res = run_cli(dst, optimize=True)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("Keccak-256 mismatch", res.stderr)

    def test_wrong_compiler_hash_fails_closed_under_optimize(self):
        with tempfile.TemporaryDirectory() as td:
            dst = Path(td)
            copy_inputs(dst)
            fake_svm = dst / "svm"
            (fake_svm / "0.8.19").mkdir(parents=True)
            (fake_svm / "0.8.19/solc-0.8.19.exe").write_bytes(b"not-a-real-solc")
            res = run_cli(dst, optimize=True, svm=fake_svm)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("Compiler SHA-256 mismatch", res.stderr)


if __name__ == "__main__":
    unittest.main()
