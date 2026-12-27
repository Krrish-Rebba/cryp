#!/usr/bin/env python3
"""Regression tests for verify_aerodrome_reproduction_v3.py under normal Python & `python -O`."""
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERIFIER = ROOT / "scripts/verify_aerodrome_reproduction_v3.py"
sys.path.insert(0, str(ROOT / "scripts"))
import verify_aerodrome_reproduction_v3 as v3  # noqa: E402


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


class TestAnchoredVerifierV3(unittest.TestCase):
    def test_valid_run_passes_normal_and_optimized(self):
        for opt in (False, True):
            with tempfile.TemporaryDirectory() as td:
                dst = Path(td)
                copy_inputs(dst)
                res = run_cli(dst, optimize=opt)
                self.assertEqual(res.returncode, 0, msg=f"opt={opt} stderr={res.stderr}")
                audit = json.loads((dst / "out.json").read_text(encoding="utf-8"))
                self.assertEqual(audit["unique_request_ids_verified"], 12)
                self.assertEqual(len(audit["all_6_historical_getcode_checks"]), 6)
                for it in audit["implementations"]:
                    self.assertTrue(it["sourcify_onchain_eq_historical_rpc"])
                    self.assertTrue(it["sourcify_immutable_offsets_eq_compiler"])

    def test_coordinated_tampering_response_and_expected_keccak_fails_closed(self):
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
                    c["expected_keccak256"] = "0x" + v3.keccak256(bytes(b)).hex()
                    break
            ev_p.write_text(json.dumps(ev), encoding="utf-8")
            res = run_cli(dst, optimize=True)
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("pinned anchor", res.stderr)

    def test_wrong_pinned_block_hash_fails_closed(self):
        with tempfile.TemporaryDirectory() as td:
            dst = Path(td)
            copy_inputs(dst)
            ev_p = dst / "reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json"
            ev = json.loads(ev_p.read_text(encoding="utf-8"))
            for c in ev["raw_calls"]:
                if c["label"] == "AerodromeV2_early_window_minus_2000_impl_getCode":
                    bad = "0x" + "ab" * 32
                    c["request"]["params"][1]["blockHash"] = bad
                    c["block_hash"] = bad
                    break
            ev_p.write_text(json.dumps(ev), encoding="utf-8")
            with self.assertRaises(v3.VerificationError) as ctx:
                v3.run_verifier(
                    dst,
                    Path(v3.os.path.expandvars(r"%USERPROFILE%\.svm")),
                    dst / "out.json",
                    pinned_ev_sha256=v3.sha256_hex(ev_p.read_bytes()),
                )
            self.assertIn("Block hash mismatch", str(ctx.exception))

    def test_duplicate_request_id_fails_closed(self):
        with tempfile.TemporaryDirectory() as td:
            dst = Path(td)
            copy_inputs(dst)
            ev_p = dst / "reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json"
            ev = json.loads(ev_p.read_text(encoding="utf-8"))
            ev["raw_calls"][1]["request"]["id"] = ev["raw_calls"][0]["request"]["id"]
            ev["raw_calls"][1]["response"]["id"] = ev["raw_calls"][0]["response"]["id"]
            ev_p.write_text(json.dumps(ev), encoding="utf-8")
            with self.assertRaises(v3.VerificationError) as ctx:
                v3.run_verifier(
                    dst,
                    Path(v3.os.path.expandvars(r"%USERPROFILE%\.svm")),
                    dst / "out.json",
                    pinned_ev_sha256=v3.sha256_hex(ev_p.read_bytes()),
                )
            self.assertIn("Duplicate JSON-RPC request ID", str(ctx.exception))

    def test_sourcify_onchain_bytecode_mismatch_fails_closed(self):
        with tempfile.TemporaryDirectory() as td:
            dst = Path(td)
            copy_inputs(dst)
            sc_p = dst / "reports/archive/sourcify_v2_aerodrome_cl_8453_0xec8e5342.json"
            sc = json.loads(sc_p.read_text(encoding="utf-8"))
            b = bytearray.fromhex(sc["runtimeBytecode"]["onchainBytecode"][2:])
            b[20] ^= 0xFF
            sc["runtimeBytecode"]["onchainBytecode"] = "0x" + b.hex()
            sc_p.write_text(json.dumps(sc), encoding="utf-8")
            prev_p = dst / "reports/phase_0_8_0_2_6_7_reproducible_build_audit.json"
            prev = json.loads(prev_p.read_text(encoding="utf-8"))
            for x in prev["implementations"]:
                if x["protocol"] == "AerodromeCL":
                    x["sourcify_full_response_sha256"] = v3.sha256_hex(sc_p.read_bytes())
            prev_p.write_text(json.dumps(prev), encoding="utf-8")
            with self.assertRaises(v3.VerificationError) as ctx:
                v3.run_verifier(
                    dst,
                    Path(v3.os.path.expandvars(r"%USERPROFILE%\.svm")),
                    dst / "out.json",
                    pinned_prev_sha256=v3.sha256_hex(prev_p.read_bytes()),
                )
            self.assertIn("Sourcify onchainBytecode != historical RPC", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
