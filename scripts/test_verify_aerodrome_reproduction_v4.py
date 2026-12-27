#!/usr/bin/env python3
"""Regression tests for verify_aerodrome_reproduction_v4.py under normal Python & `python -O`."""
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERIFIER = ROOT / "scripts/verify_aerodrome_reproduction_v4.py"
sys.path.insert(0, str(ROOT / "scripts"))
import verify_aerodrome_reproduction_v4 as v4  # noqa: E402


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


def run_cli(root: Path, optimize: bool = True) -> subprocess.CompletedProcess:
    cmd = [sys.executable]
    if optimize:
        cmd.append("-O")
    cmd.extend([str(VERIFIER), "--root", str(root), "--output", str(root / "out.json")])
    return subprocess.run(cmd, text=True, capture_output=True, timeout=120)


class TestRangeIntegrityVerifierV4(unittest.TestCase):
    def test_valid_run_passes_normal_and_optimized(self):
        for opt in (False, True):
            with tempfile.TemporaryDirectory() as td:
                dst = Path(td)
                copy_inputs(dst)
                res = run_cli(dst, optimize=opt)
                self.assertEqual(res.returncode, 0, msg=f"opt={opt} stderr={res.stderr}")
                audit = json.loads((dst / "out.json").read_text(encoding="utf-8"))
                self.assertEqual(audit["python_optimize_flag"], 1 if opt else 0)
                for it in audit["implementations"]:
                    self.assertTrue(it["immutable_ranges_3way_match"])
                    self.assertTrue(it["zero_overlapping_exclusions"])

    def test_coordinated_tampering_fails_closed(self):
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
                    c["expected_keccak256"] = "0x" + v4.keccak256(bytes(b)).hex()
                    break
            ev_p.write_text(json.dumps(ev), encoding="utf-8")
            res = run_cli(dst, optimize=True)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("pinned anchor", res.stderr)

    def test_unexpected_transformation_reason_rejected(self):
        dummy_bin = b"\x00" * 100
        with self.assertRaises(v4.VerificationError) as ctx:
            v4.validate_transformations_and_ranges(
                transforms=[{"id": "1", "type": "replace", "offset": 10, "reason": "arbitraryPatch"}],
                sc_imm_refs={},
                compiler_imm_refs={},
                hist_bin=dummy_bin,
                local_bin=dummy_bin,
                proto="Test",
            )
        self.assertIn("unexpected transformation reason", str(ctx.exception))

    def test_duplicate_transformation_record_rejected(self):
        dummy_bin = b"\x00" * 100
        with self.assertRaises(v4.VerificationError) as ctx:
            v4.validate_transformations_and_ranges(
                transforms=[
                    {"id": "1", "type": "replace", "offset": 10, "reason": "immutable"},
                    {"id": "1", "type": "replace", "offset": 10, "reason": "immutable"},
                ],
                sc_imm_refs={"1": [{"start": 10, "length": 32}]},
                compiler_imm_refs={"1": [{"start": 10, "length": 32}]},
                hist_bin=dummy_bin,
                local_bin=dummy_bin,
                proto="Test",
            )
        self.assertIn("duplicate transformation", str(ctx.exception))

    def test_immutable_length_mismatch_rejected(self):
        dummy_bin = b"\x00" * 100
        with self.assertRaises(v4.VerificationError) as ctx:
            v4.validate_transformations_and_ranges(
                transforms=[{"id": "1", "type": "replace", "offset": 10, "reason": "immutable"}],
                sc_imm_refs={"1": [{"start": 10, "length": 32}]},
                compiler_imm_refs={"1": [{"start": 10, "length": 16}]},
                hist_bin=dummy_bin,
                local_bin=dummy_bin,
                proto="Test",
            )
        self.assertIn("immutableReferences", str(ctx.exception))

    def test_overlapping_immutable_ranges_rejected(self):
        dummy_bin = b"\x00" * 100
        with self.assertRaises(v4.VerificationError) as ctx:
            v4.validate_transformations_and_ranges(
                transforms=[
                    {"id": "1", "type": "replace", "offset": 10, "reason": "immutable"},
                    {"id": "2", "type": "replace", "offset": 20, "reason": "immutable"},
                ],
                sc_imm_refs={"1": [{"start": 10, "length": 32}], "2": [{"start": 20, "length": 32}]},
                compiler_imm_refs={"1": [{"start": 10, "length": 32}], "2": [{"start": 20, "length": 32}]},
                hist_bin=dummy_bin,
                local_bin=dummy_bin,
                proto="Test",
            )
        self.assertIn("overlapping exclusion ranges", str(ctx.exception))

    def test_malformed_transformation_offset_rejected(self):
        dummy_bin = b"\x00" * 100
        with self.assertRaises(v4.VerificationError) as ctx:
            v4.validate_transformations_and_ranges(
                transforms=[{"id": "1", "type": "replace", "offset": "10", "reason": "immutable"}],
                sc_imm_refs={},
                compiler_imm_refs={},
                hist_bin=dummy_bin,
                local_bin=dummy_bin,
                proto="Test",
            )
        self.assertIn("malformed transformation offset", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
