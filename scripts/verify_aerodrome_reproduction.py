#!/usr/bin/env python3
"""Standalone offline verifier for AerodromeV2 & AerodromeCL local bytecode reproduction.

Consumes ONLY committed archive files under reports/archive/ and complete historical
raw RPC evidence in reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json.
Makes zero network requests. Exits non-zero if even one differing byte falls outside
validated compiler immutableReferences or Sourcify cborAuxdata metadata exclusions.
"""
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

CBOR_IPFS_MAGIC = bytes.fromhex("a26469706673")  # {"ipfs": ...}


def keccak256(data: bytes) -> bytes:
    """Standard Keccak-256 (0x01 padding, NOT NIST SHA3 0x06) using LFSR round constants."""
    rc_list = []
    lfsr = 1
    for _ in range(24):
        rc = 0
        for j in range(7):
            if lfsr & 1:
                rc |= 1 << ((1 << j) - 1)
            lfsr = ((lfsr << 1) ^ (0x71 if (lfsr & 0x80) else 0)) & 0xFF
        rc_list.append(rc)
    rot = [
        [0, 36, 3, 41, 18],
        [1, 44, 10, 45, 2],
        [62, 6, 43, 15, 61],
        [28, 55, 25, 21, 56],
        [27, 20, 39, 8, 14],
    ]

    def rol(x: int, n: int) -> int:
        return ((x << n) | (x >> (64 - n))) & 0xFFFFFFFFFFFFFFFF

    def f1600(st):
        for rc in rc_list:
            c = [st[x] ^ st[x + 5] ^ st[x + 10] ^ st[x + 15] ^ st[x + 20] for x in range(5)]
            d = [c[(x - 1) % 5] ^ rol(c[(x + 1) % 5], 1) for x in range(5)]
            st = [st[x + 5 * y] ^ d[x] for y in range(5) for x in range(5)]
            b = [0] * 25
            for x in range(5):
                for y in range(5):
                    b[y + 5 * ((2 * x + 3 * y) % 5)] = rol(st[x + 5 * y], rot[x][y])
            st = [
                b[x + 5 * y] ^ ((~b[(x + 1) % 5 + 5 * y]) & b[(x + 2) % 5 + 5 * y])
                for y in range(5)
                for x in range(5)
            ]
            st[0] ^= rc
        return st

    rate = 136
    buf = bytearray(data)
    buf.append(0x01)
    while len(buf) % rate != 0:
        buf.append(0x00)
    buf[-1] |= 0x80
    st = [0] * 25
    for off in range(0, len(buf), rate):
        for i in range(rate // 8):
            st[i] ^= int.from_bytes(buf[off + 8 * i : off + 8 * (i + 1)], "little")
        st = f1600(st)
    return b"".join(st[i].to_bytes(8, "little") for i in range(4))


def sha256_hex(data: bytes) -> str:
    return "0x" + hashlib.sha256(data).hexdigest()


def main() -> int:
    # Self-test Keccak-256 against the standard empty-string test vector.
    assert (
        keccak256(b"").hex()
        == "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
    ), "keccak256 self-test failed"

    root = Path(__file__).resolve().parent.parent
    svm = Path(os.environ.get("SVM_HOME", os.path.expandvars(r"%USERPROFILE%\.svm")))
    ev_path = root / "reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json"
    prev_path = root / "reports/phase_0_8_0_2_6_7_reproducible_build_audit.json"
    out_path = root / "reports/phase_0_8_0_2_6_9_standalone_reproduction_audit.json"

    ev = json.loads(ev_path.read_text(encoding="utf-8"))
    prev = json.loads(prev_path.read_text(encoding="utf-8"))
    prev_by_proto = {x["protocol"]: x for x in prev["implementations"]}

    hist_by_proto = {}
    expected_k256_by_proto = {}
    for c in ev["raw_calls"]:
        if c["request"]["method"] == "eth_getCode":
            raw_hex = c["response"]["result"]
            hist_by_proto[c["protocol"]] = bytes.fromhex(raw_hex[2:])
            expected_k256_by_proto[c["protocol"]] = c["expected_keccak256"]

    specs = [
        {
            "protocol": "AerodromeV2",
            "solc_version": "0.8.19",
            "expected_solc_sha256": "0x00d3b5ca64b097964ed6d70d9805a63fdd27113b07c1b2559dbfdd579f994508",
            "sourcify_archive": "reports/archive/sourcify_v2_aerodrome_v2_8453_0xa4e46b4f.json",
            "std_json_archive": "reports/archive/std_json_aerodrome_v2_0_8_19.json",
            "file_key": "Pool.sol",
            "contract_name": "Pool",
        },
        {
            "protocol": "AerodromeCL",
            "solc_version": "0.7.6",
            "expected_solc_sha256": "0x9214e06741c5cb51a61d745697c905f37480c0c8da1d5ac69e3bacda0063dfa5",
            "sourcify_archive": "reports/archive/sourcify_v2_aerodrome_cl_8453_0xec8e5342.json",
            "std_json_archive": "reports/archive/std_json_aerodrome_cl_0_7_6.json",
            "file_key": "contracts/core/CLPool.sol",
            "contract_name": "CLPool",
        },
    ]

    report_items = []
    any_unexplained = False

    for sp in specs:
        proto = sp["protocol"]
        ver = sp["solc_version"]
        solc_exe = svm / ver / f"solc-{ver}.exe"
        if not solc_exe.exists():
            print(f"ERROR: pinned compiler binary missing: {solc_exe}", file=sys.stderr)
            return 2

        solc_sha = sha256_hex(solc_exe.read_bytes())
        if solc_sha != sp["expected_solc_sha256"]:
            print(f"ERROR: compiler SHA-256 mismatch for {ver}: {solc_sha}", file=sys.stderr)
            return 2
        ver_out = " | ".join(
            subprocess.check_output([str(solc_exe), "--version"], text=True).strip().splitlines()
        )

        sc_bytes = (root / sp["sourcify_archive"]).read_bytes()
        std_bytes = (root / sp["std_json_archive"]).read_bytes()
        sc_sha = sha256_hex(sc_bytes)
        std_sha = sha256_hex(std_bytes)
        p = prev_by_proto[proto]
        assert sc_sha == p["sourcify_full_response_sha256"], f"{proto} sourcify archive sha mismatch"
        assert std_sha == p["std_json_input_sha256"], f"{proto} stdJsonInput archive sha mismatch"

        std_in = json.loads(std_bytes.decode("utf-8"))
        std_in.setdefault("settings", {})["outputSelection"] = {
            "*": {
                "*": [
                    "evm.deployedBytecode.object",
                    "evm.deployedBytecode.immutableReferences",
                    "metadata",
                ]
            }
        }
        cmd = [str(solc_exe), "--standard-json"]
        proc = subprocess.run(
            cmd, input=json.dumps(std_in), text=True, capture_output=True, timeout=120
        )
        if proc.returncode != 0:
            print(f"ERROR: solc failed for {proto}: {proc.stderr}", file=sys.stderr)
            return 2
        out = json.loads(proc.stdout)
        errors = [e for e in out.get("errors", []) if e.get("severity") == "error"]
        if errors:
            print(f"ERROR: compile errors for {proto}: {errors}", file=sys.stderr)
            return 2

        dep = out["contracts"][sp["file_key"]][sp["contract_name"]]["evm"]["deployedBytecode"]
        local_bin = bytes.fromhex(dep["object"])
        imm_refs = dep.get("immutableReferences", {})
        hist_bin = hist_by_proto[proto]
        hist_k256 = "0x" + keccak256(hist_bin).hex()
        assert hist_k256 == expected_k256_by_proto[proto], f"{proto} historical keccak mismatch"
        local_k256 = "0x" + keccak256(local_bin).hex()

        if len(local_bin) != len(hist_bin):
            print(f"ERROR: runtime length mismatch for {proto}", file=sys.stderr)
            return 1

        # Build SEPARATE provenance-tagged exclusion maps:
        # 1) compiler_immutableReferences (directly from solc output)
        # 2) sourcify_cborAuxdata (from Sourcify transformation metadata + CBOR header validation)
        imm_mask = {}
        imm_ranges = []
        for imm_id, slots in sorted(imm_refs.items()):
            for sl in slots:
                s, length = int(sl["start"]), int(sl["length"])
                imm_ranges.append({"id": imm_id, "start": s, "end_exclusive": s + length, "length": length})
                for i in range(s, s + length):
                    imm_mask[i] = f"compiler_immutableReferences:{imm_id}"

        sc_json = json.loads(sc_bytes.decode("utf-8"))
        cbor_mask = {}
        cbor_ranges = []
        for tr in sc_json["runtimeBytecode"].get("transformations", []):
            if tr.get("reason") == "cborAuxdata":
                off = int(tr["offset"])
                # Verify CBOR payload starts with {"ipfs": ...} (0xa26469706673)
                assert (
                    hist_bin[off : off + len(CBOR_IPFS_MAGIC)] == CBOR_IPFS_MAGIC
                ), f"{proto} cborAuxdata at {off} lacks expected CBOR ipfs magic header"
                # Verify local compiler output also has CBOR ipfs header at exact same offset
                assert (
                    local_bin[off : off + len(CBOR_IPFS_MAGIC)] == CBOR_IPFS_MAGIC
                ), f"{proto} local output at {off} lacks expected CBOR ipfs magic header"
                # Derive exact CBOR length from the 2-byte big-endian trailer right after the CBOR object
                # Standard Solidity metadata: 51-byte CBOR + 2-byte length = 53 bytes total
                cbor_len = int.from_bytes(hist_bin[off + 51 : off + 53], "big")
                assert cbor_len == 51, f"{proto} unexpected CBOR length {cbor_len} at offset {off}"
                cbor_ranges.append(
                    {
                        "offset": off,
                        "end_exclusive": off + cbor_len,
                        "cbor_length": cbor_len,
                        "magic_verified": True,
                        "historical_cbor_hex": hist_bin[off : off + cbor_len].hex(),
                        "local_cbor_hex": local_bin[off : off + cbor_len].hex(),
                    }
                )
                for i in range(off, off + cbor_len):
                    cbor_mask[i] = f"sourcify_cborAuxdata:{off}"

        # Compute COMPLETE byte-by-byte diff list
        byte_diffs = []
        imm_diff_count = 0
        cbor_diff_count = 0
        unexplained_count = 0
        for i in range(len(hist_bin)):
            if local_bin[i] != hist_bin[i]:
                if i in imm_mask:
                    prov = imm_mask[i]
                    imm_diff_count += 1
                elif i in cbor_mask:
                    prov = cbor_mask[i]
                    cbor_diff_count += 1
                else:
                    prov = "UNEXPLAINED"
                    unexplained_count += 1
                    any_unexplained = True
                byte_diffs.append(
                    {
                        "offset": i,
                        "local_byte": f"0x{local_bin[i]:02x}",
                        "historical_byte": f"0x{hist_bin[i]:02x}",
                        "exclusion_provenance": prov,
                    }
                )

        report_items.append(
            {
                "protocol": proto,
                "implementation_address": p["implementation_address"],
                "compiler_invocation": cmd,
                "compiler_version_output": ver_out,
                "compiler_binary_sha256": solc_sha,
                "sourcify_archive_file": sp["sourcify_archive"],
                "sourcify_archive_sha256": sc_sha,
                "sourcify_archive_matches_0_8_0_2_6_7": True,
                "std_json_archive_file": sp["std_json_archive"],
                "std_json_archive_sha256": std_sha,
                "std_json_archive_matches_0_8_0_2_6_7": True,
                "contract_fqn": f"{sp['file_key']}:{sp['contract_name']}",
                "runtime_len_bytes": len(hist_bin),
                "historical_onchain_keccak256": hist_k256,
                "historical_onchain_sha256": sha256_hex(hist_bin),
                "local_recompiled_keccak256": local_k256,
                "local_recompiled_sha256": sha256_hex(local_bin),
                "raw_exact_match": local_bin == hist_bin,
                "exclusions_compiler_immutable_references": imm_ranges,
                "exclusions_sourcify_cbor_auxdata": cbor_ranges,
                "diff_count_total": len(byte_diffs),
                "diff_count_compiler_immutable_references": imm_diff_count,
                "diff_count_sourcify_cbor_auxdata": cbor_diff_count,
                "diff_count_unexplained": unexplained_count,
                "byte_diffs": byte_diffs,
                "status": "LOCAL_REPRODUCTION_VERIFIED" if unexplained_count == 0 else "IDENTITY_INCOMPLETE",
            }
        )

    audit = {
        "chain_id": 8453,
        "phase": "0.8.0.2.6.9",
        "title": "Standalone Offline Byte-by-Byte Reproduction Audit",
        "verifier_script": "scripts/verify_aerodrome_reproduction.py",
        "network_calls_made": 0,
        "raw_rpc_evidence_source": "reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json",
        "overall_status": "LOCAL_REPRODUCTION_VERIFIED" if not any_unexplained else "IDENTITY_INCOMPLETE",
        "implementations": report_items,
    }
    out_path.write_text(json.dumps(audit, indent=2), encoding="utf-8")

    for it in report_items:
        print(
            f"{it['protocol']}: len={it['runtime_len_bytes']} "
            f"total_diffs={it['diff_count_total']} "
            f"(imm={it['diff_count_compiler_immutable_references']}, "
            f"cbor={it['diff_count_sourcify_cbor_auxdata']}, "
            f"unexplained={it['diff_count_unexplained']}) "
            f"status={it['status']}"
        )
    print(f"wrote {out_path}")
    return 1 if any_unexplained else 0


if __name__ == "__main__":
    raise SystemExit(main())
