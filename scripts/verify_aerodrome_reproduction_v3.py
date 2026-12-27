#!/usr/bin/env python3
"""Hardened fail-closed offline verifier v3 (Phase 0.8.0.2.6.11).

Adds three integrity tightening guarantees on top of v2 (zero `assert` statements):
1. Independently pinned SHA-256 integrity anchors for BOTH raw RPC evidence and prior audit
   manifest — defeats coordinated tampering (altering both response and expected_keccak256).
2. Explicit Sourcify `runtimeBytecode.onchainBytecode == historical RPC eth_getCode` byte-for-byte
   cross-validation BEFORE applying any Sourcify transformation offsets, PLUS cross-validation
   that every Sourcify `immutable` transformation offset agrees with compiler `immutableReferences`.
3. Pinned expected historical `(block_number, block_hash)` pairs across all 3 windows AND unique
   JSON-RPC request IDs across all 12 recorded calls.
"""
import argparse
import hashlib
import json
import os
import platform
import subprocess
import sys
from pathlib import Path

# Independently pinned SHA-256 anchors from committed Phase 0.8.0.2.6.7 (commit a9566ea).
PINNED_RAW_RPC_EVIDENCE_SHA256 = (
    "0xdb8e46a02b6580f2c27e80fded0465937e30ac6ba09cdcd97f201bcc2e3dc5ae"
)
PINNED_PRIOR_AUDIT_SHA256 = (
    "0xebc7e1d95ad4b50960e839443a6672a0601b087bbc357fe3d35b2be4172cb878"
)

# Pinned expected historical Base Mainnet windows.
PINNED_WINDOWS = {
    75917691: "0x5bfb20275dd3b4d7be4db9c58aeb17504cc4989a2583c3c79bd55e694ad4382d",
    75918691: "0x39c1c77afe9febc40d10264027b4d0a6c0b15b384bc605767ce1c5a0cda0093c",
    75919691: "0x4ce0908385c4fe5fcfc0431457a6da22b93a7ee1a716d02c83e635efc3b40eb3",
}

CBOR_PREFIX = bytes.fromhex("a264697066735822")  # map(2), "ipfs", bstr(34)
CBOR_SOLC_MARKER = bytes.fromhex("64736f6c6343")  # "solc", bstr(3)
EXPECTED_SOLC_CBOR_LEN = 51
EXPECTED_CBOR_WITH_LEN = 53


class VerificationError(RuntimeError):
    pass


def require(cond: bool, msg: str) -> None:
    if not cond:
        raise VerificationError(msg)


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


def is_hex_bytes(s: str, expected_byte_len: int | None = None) -> bool:
    if not isinstance(s, str) or not s.startswith("0x"):
        return False
    body = s[2:]
    if len(body) % 2 != 0:
        return False
    if expected_byte_len is not None and len(body) != expected_byte_len * 2:
        return False
    try:
        bytes.fromhex(body)
        return True
    except ValueError:
        return False


def validate_solidity_cbor_metadata(buf: bytes, off: int, label: str) -> dict:
    require(
        off >= 0 and off + EXPECTED_CBOR_WITH_LEN <= len(buf),
        f"{label}: CBOR range [{off}, {off + EXPECTED_CBOR_WITH_LEN}) out of bounds (len={len(buf)})",
    )
    seg = buf[off : off + EXPECTED_CBOR_WITH_LEN]
    require(seg[0:8] == CBOR_PREFIX, f"{label}: invalid CBOR ipfs prefix at {off}")
    require(seg[8:10] == b"\x12\x20", f"{label}: invalid IPFS CIDv0 multihash prefix at {off}")
    require(seg[42:48] == CBOR_SOLC_MARKER, f"{label}: invalid CBOR solc marker at {off}")
    tail_len = int.from_bytes(seg[51:53], "big")
    require(
        tail_len == EXPECTED_SOLC_CBOR_LEN,
        f"{label}: unexpected CBOR length suffix {tail_len} != {EXPECTED_SOLC_CBOR_LEN} at {off}",
    )
    return {
        "offset": off,
        "end_exclusive": off + EXPECTED_SOLC_CBOR_LEN,
        "cbor_length": tail_len,
        "embedded_solc": f"{seg[48]}.{seg[49]}.{seg[50]}",
        "ipfs_multihash_hex": seg[8:42].hex(),
    }


def run_verifier(
    root: Path,
    svm: Path,
    out_path: Path,
    ev_rel: str = "reports/phase_0_8_0_2_6_7_complete_raw_rpc_evidence.json",
    prev_rel: str = "reports/phase_0_8_0_2_6_7_reproducible_build_audit.json",
    pinned_ev_sha256: str = PINNED_RAW_RPC_EVIDENCE_SHA256,
    pinned_prev_sha256: str = PINNED_PRIOR_AUDIT_SHA256,
) -> dict:
    require(
        keccak256(b"").hex()
        == "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
        "Keccak-256 empty-string self-test failed",
    )

    ev_path = root / ev_rel
    prev_path = root / prev_rel
    require(ev_path.is_file(), f"Missing raw RPC evidence file: {ev_path}")
    require(prev_path.is_file(), f"Missing prior audit manifest file: {prev_path}")

    ev_bytes = ev_path.read_bytes()
    prev_bytes = prev_path.read_bytes()
    ev_sha = sha256_hex(ev_bytes)
    prev_sha = sha256_hex(prev_bytes)

    # 1. Independently pinned integrity anchors defeat coordinated tampering.
    require(
        ev_sha == pinned_ev_sha256,
        f"Raw RPC evidence SHA-256 mismatch vs pinned anchor: {ev_sha} != {pinned_ev_sha256}",
    )
    require(
        prev_sha == pinned_prev_sha256,
        f"Prior audit manifest SHA-256 mismatch vs pinned anchor: {prev_sha} != {pinned_prev_sha256}",
    )

    ev = json.loads(ev_bytes.decode("utf-8"))
    prev = json.loads(prev_bytes.decode("utf-8"))
    prev_by_proto = {x["protocol"]: x for x in prev["implementations"]}

    raw_calls = ev.get("raw_calls", [])
    require(len(raw_calls) == 12, f"Expected 12 total raw calls, found {len(raw_calls)}")

    # Require unique request IDs across ALL 12 calls.
    seen_req_ids = set()
    for c in raw_calls:
        rid = c.get("request", {}).get("id")
        resp_id = c.get("response", {}).get("id")
        require(rid is not None and rid == resp_id, f"Request/response ID mismatch in {c.get('label')}")
        require(rid not in seen_req_ids, f"Duplicate JSON-RPC request ID {rid} in {c.get('label')}")
        seen_req_ids.add(rid)

    specs = [
        {
            "protocol": "AerodromeV2",
            "expected_impl": "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7",
            "solc_version": "0.8.19",
            "expected_solc_sha256": "0x00d3b5ca64b097964ed6d70d9805a63fdd27113b07c1b2559dbfdd579f994508",
            "sourcify_archive": "reports/archive/sourcify_v2_aerodrome_v2_8453_0xa4e46b4f.json",
            "std_json_archive": "reports/archive/std_json_aerodrome_v2_0_8_19.json",
            "file_key": "Pool.sol",
            "contract_name": "Pool",
        },
        {
            "protocol": "AerodromeCL",
            "expected_impl": "0xec8e5342b19977b4ef8892e02d8daecfa1315831",
            "solc_version": "0.7.6",
            "expected_solc_sha256": "0x9214e06741c5cb51a61d745697c905f37480c0c8da1d5ac69e3bacda0063dfa5",
            "sourcify_archive": "reports/archive/sourcify_v2_aerodrome_cl_8453_0xec8e5342.json",
            "std_json_archive": "reports/archive/std_json_aerodrome_cl_0_7_6.json",
            "file_key": "contracts/core/CLPool.sol",
            "contract_name": "CLPool",
        },
    ]
    expected_impl_map = {s["protocol"]: s["expected_impl"].lower() for s in specs}

    # 3. Validate ALL 6 historical eth_getCode responses against pinned (block_number, block_hash) pairs.
    getcode_calls = [c for c in raw_calls if c.get("request", {}).get("method") == "eth_getCode"]
    require(len(getcode_calls) == 6, f"Expected 6 eth_getCode responses, found {len(getcode_calls)}")

    hist_by_proto: dict[str, list[dict]] = {"AerodromeV2": [], "AerodromeCL": []}
    seen_windows: dict[str, set[int]] = {"AerodromeV2": set(), "AerodromeCL": set()}
    all_6_checks = []
    for c in getcode_calls:
        proto = c.get("protocol")
        require(proto in expected_impl_map, f"Unexpected protocol: {proto}")
        req = c["request"]
        resp = c["response"]
        params = req.get("params", [])
        require(len(params) == 2 and isinstance(params[1], dict), f"Invalid params in {c.get('label')}")
        addr = str(params[0]).lower()
        require(addr == expected_impl_map[proto], f"Address mismatch in {c.get('label')}: {addr}")
        bnum = c.get("block_number")
        bh = str(params[1].get("blockHash", "")).lower()
        require(bnum in PINNED_WINDOWS, f"Unexpected block_number {bnum} in {c.get('label')}")
        require(
            bh == PINNED_WINDOWS[bnum].lower(),
            f"Block hash mismatch for block {bnum} in {c.get('label')}: {bh} != {PINNED_WINDOWS[bnum]}",
        )
        require(
            str(c.get("block_hash", "")).lower() == bh,
            f"Record block_hash disagrees with request blockHash in {c.get('label')}",
        )
        seen_windows[proto].add(bnum)

        hex_res = resp.get("result", "")
        require(is_hex_bytes(hex_res), f"Invalid hex result in {c.get('label')}")
        raw_b = bytes.fromhex(hex_res[2:])
        k256 = "0x" + keccak256(raw_b).hex()
        exp_k256 = c.get("expected_keccak256", "")
        require(k256 == exp_k256, f"Keccak-256 mismatch in {c.get('label')}: {k256} != {exp_k256}")
        hist_by_proto[proto].append({"label": c.get("label"), "block_number": bnum, "block_hash": bh, "bytes": raw_b})
        all_6_checks.append(
            {
                "label": c.get("label"),
                "protocol": proto,
                "request_id": req["id"],
                "block_number": bnum,
                "block_hash": bh,
                "implementation_address": addr,
                "byte_len": len(raw_b),
                "recomputed_keccak256": k256,
                "matches_pinned_window": True,
                "matches_expected_keccak": True,
            }
        )

    for proto in ("AerodromeV2", "AerodromeCL"):
        require(
            seen_windows[proto] == set(PINNED_WINDOWS.keys()),
            f"{proto} did not cover all 3 pinned historical windows: {seen_windows[proto]}",
        )
        ref = hist_by_proto[proto][0]["bytes"]
        for it in hist_by_proto[proto][1:]:
            require(it["bytes"] == ref, f"Bytecode changed across windows for {proto}: {it['label']}")

    input_manifest = [
        {"path": ev_rel, "sha256": ev_sha, "pinned_anchor_sha256": pinned_ev_sha256, "len_bytes": len(ev_bytes)},
        {"path": prev_rel, "sha256": prev_sha, "pinned_anchor_sha256": pinned_prev_sha256, "len_bytes": len(prev_bytes)},
    ]

    report_items = []
    for sp in specs:
        proto = sp["protocol"]
        ver = sp["solc_version"]
        solc_exe = svm / ver / f"solc-{ver}.exe"
        require(solc_exe.is_file(), f"Pinned compiler binary missing: {solc_exe}")
        solc_sha = sha256_hex(solc_exe.read_bytes())
        require(
            solc_sha == sp["expected_solc_sha256"],
            f"Compiler SHA-256 mismatch for {ver}: {solc_sha}",
        )
        ver_out = " | ".join(
            subprocess.check_output([str(solc_exe), "--version"], text=True).strip().splitlines()
        )

        sc_bytes = (root / sp["sourcify_archive"]).read_bytes()
        std_bytes = (root / sp["std_json_archive"]).read_bytes()
        sc_sha = sha256_hex(sc_bytes)
        std_sha = sha256_hex(std_bytes)
        p = prev_by_proto[proto]
        require(sc_sha == p["sourcify_full_response_sha256"], f"{proto} Sourcify archive SHA-256 mismatch")
        require(std_sha == p["std_json_input_sha256"], f"{proto} stdJsonInput archive SHA-256 mismatch")
        input_manifest.append({"path": sp["sourcify_archive"], "sha256": sc_sha, "len_bytes": len(sc_bytes)})
        input_manifest.append({"path": sp["std_json_archive"], "sha256": std_sha, "len_bytes": len(std_bytes)})

        hist_bin = hist_by_proto[proto][0]["bytes"]
        sc_json = json.loads(sc_bytes.decode("utf-8"))

        # 2a. Explicit Sourcify onchainBytecode == historical RPC eth_getCode cross-validation.
        sc_onchain_hex = sc_json.get("runtimeBytecode", {}).get("onchainBytecode", "")
        require(is_hex_bytes(sc_onchain_hex), f"{proto} invalid Sourcify onchainBytecode hex")
        sc_onchain_bin = bytes.fromhex(sc_onchain_hex[2:])
        require(
            sc_onchain_bin == hist_bin,
            f"{proto} Sourcify onchainBytecode != historical RPC eth_getCode bytecode",
        )

        std_in = json.loads(std_bytes.decode("utf-8"))
        std_in.setdefault("settings", {})["outputSelection"] = {
            "*": {"*": ["evm.deployedBytecode.object", "evm.deployedBytecode.immutableReferences", "metadata"]}
        }
        cmd = [str(solc_exe), "--standard-json"]
        proc = subprocess.run(cmd, input=json.dumps(std_in), text=True, capture_output=True, timeout=120)
        require(proc.returncode == 0, f"solc failed for {proto}: {proc.stderr}")
        out = json.loads(proc.stdout)
        errors = [e for e in out.get("errors", []) if e.get("severity") == "error"]
        require(not errors, f"solc compile errors for {proto}: {errors[:2]}")

        dep = out["contracts"][sp["file_key"]][sp["contract_name"]]["evm"]["deployedBytecode"]
        local_bin = bytes.fromhex(dep["object"])
        imm_refs = dep.get("immutableReferences", {})
        require(len(local_bin) == len(hist_bin), f"{proto} runtime length mismatch")

        # 2b. Cross-validate Sourcify `immutable` transformations agree with compiler `immutableReferences`.
        imm_mask: dict[int, str] = {}
        imm_ranges = []
        compiler_imm_offsets = set()
        for imm_id, slots in sorted(imm_refs.items()):
            for sl in slots:
                s, length = int(sl["start"]), int(sl["length"])
                require(0 <= s and s + length <= len(hist_bin), f"{proto} invalid immutable range {s}+{length}")
                imm_ranges.append({"id": imm_id, "start": s, "end_exclusive": s + length, "length": length})
                compiler_imm_offsets.add(s)
                for i in range(s, s + length):
                    imm_mask[i] = f"compiler_immutableReferences:{imm_id}"

        transforms = sc_json["runtimeBytecode"].get("transformations", [])
        sourcify_imm_offsets = {int(t["offset"]) for t in transforms if t.get("reason") == "immutable"}
        require(
            sourcify_imm_offsets == compiler_imm_offsets,
            f"{proto} Sourcify immutable offsets {sorted(sourcify_imm_offsets)} != compiler offsets {sorted(compiler_imm_offsets)}",
        )

        cbor_mask: dict[int, str] = {}
        cbor_ranges = []
        for tr in transforms:
            if tr.get("reason") == "cborAuxdata":
                off = int(tr["offset"])
                h_meta = validate_solidity_cbor_metadata(hist_bin, off, f"{proto}.hist")
                l_meta = validate_solidity_cbor_metadata(local_bin, off, f"{proto}.local")
                cbor_ranges.append({"offset": off, "historical": h_meta, "local": l_meta})
                for i in range(off, off + EXPECTED_SOLC_CBOR_LEN):
                    cbor_mask[i] = f"sourcify_cborAuxdata:{off}"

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
                byte_diffs.append(
                    {
                        "offset": i,
                        "local_byte": f"0x{local_bin[i]:02x}",
                        "historical_byte": f"0x{hist_bin[i]:02x}",
                        "exclusion_provenance": prov,
                    }
                )
        require(unexplained_count == 0, f"{proto}: {unexplained_count} unexplained differing byte(s)")

        report_items.append(
            {
                "protocol": proto,
                "implementation_address": sp["expected_impl"],
                "compiler_invocation": cmd,
                "compiler_version_output": ver_out,
                "compiler_binary_sha256": solc_sha,
                "contract_fqn": f"{sp['file_key']}:{sp['contract_name']}",
                "runtime_len_bytes": len(hist_bin),
                "sourcify_onchain_eq_historical_rpc": True,
                "sourcify_immutable_offsets_eq_compiler": True,
                "historical_windows_verified_equal": 3,
                "historical_onchain_keccak256": "0x" + keccak256(hist_bin).hex(),
                "local_recompiled_keccak256": "0x" + keccak256(local_bin).hex(),
                "exclusions_compiler_immutable_references": imm_ranges,
                "exclusions_sourcify_cbor_auxdata": cbor_ranges,
                "diff_count_total": len(byte_diffs),
                "diff_count_compiler_immutable_references": imm_diff_count,
                "diff_count_sourcify_cbor_auxdata": cbor_diff_count,
                "diff_count_unexplained": unexplained_count,
                "byte_diffs": byte_diffs,
                "status": "LOCAL_REPRODUCTION_VERIFIED",
            }
        )

    audit = {
        "chain_id": 8453,
        "phase": "0.8.0.2.6.11",
        "title": "Evidence-Anchored & Sourcify/RPC Cross-Validated Offline Reproduction Audit",
        "verifier_script": "scripts/verify_aerodrome_reproduction_v3.py",
        "python_version": platform.python_version(),
        "python_optimize_flag": sys.flags.optimize,
        "network_calls_made": 0,
        "pinned_windows": {str(k): v for k, v in PINNED_WINDOWS.items()},
        "unique_request_ids_verified": len(seen_req_ids),
        "input_manifest_sha256": input_manifest,
        "all_6_historical_getcode_checks": all_6_checks,
        "overall_status": "LOCAL_REPRODUCTION_VERIFIED",
        "implementations": report_items,
    }
    out_path.write_text(json.dumps(audit, indent=2), encoding="utf-8")
    return audit


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    ap.add_argument("--svm", type=Path, default=Path(os.environ.get("SVM_HOME", os.path.expandvars(r"%USERPROFILE%\.svm"))))
    ap.add_argument("--output", type=Path, default=None)
    args = ap.parse_args()
    out_path = args.output or (args.root / "reports/phase_0_8_0_2_6_11_anchored_reproduction_audit.json")
    try:
        audit = run_verifier(args.root, args.svm, out_path)
    except VerificationError as exc:
        print(f"VERIFICATION_FAILED: {exc}", file=sys.stderr)
        return 1
    for it in audit["implementations"]:
        print(
            f"{it['protocol']}: len={it['runtime_len_bytes']} "
            f"total_diffs={it['diff_count_total']} "
            f"(imm={it['diff_count_compiler_immutable_references']}, "
            f"cbor={it['diff_count_sourcify_cbor_auxdata']}, "
            f"unexplained={it['diff_count_unexplained']}) "
            f"sc_eq_rpc={it['sourcify_onchain_eq_historical_rpc']} "
            f"imm_eq={it['sourcify_immutable_offsets_eq_compiler']} "
            f"status={it['status']}"
        )
    print(f"wrote {out_path} (optimize={audit['python_optimize_flag']}, unique_ids={audit['unique_request_ids_verified']})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
