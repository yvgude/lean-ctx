#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Check the Engine and colocated SDK contract before compiling release artifacts.

The monorepo release tests the SDK from the same checkout as the Engine. This
gate never downloads another repository or treats unavailable evidence as a pass.
The Apache host export has neither `sdk/` nor `ee/`: it is reported as an
Engine-only checkout. It still has to build a pair the SDK admits: the
interface, schema and transport the Engine source speaks, with the version it
builds, must be one of the pairs in `scripts/sdk-engine-pairs.json`. That file
holds only the version tuples of the SDK matrix (no evidence, no prose), so the
SDK-licensed matrix itself stays inside `sdk/`. A checkout with the SDK refuses
a pairs file that differs from the tuples of the SDK's matrix, so it cannot
fall behind unnoticed; `--write-pairs` regenerates it from the SDK matrix.
"""
from __future__ import annotations

import argparse
import ast
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import sys
import tomllib

ROOT = Path(__file__).resolve().parent.parent
SDK_CONSTANT_NAME = "SUPPORTED_AGENT_TOOLS_ENGINE_VERSION"
SDK_CONSTANT_PATH = "sdk/src/leanctx_sdk/agent.py"
ENGINE_GATE = "scripts/verify-engine-agent-tools.py"
# The matrix of (interface, schema, transport, engine) pairs the SDK accepts a
# hello for is validated by ONE module. It lies next to this gate and, byte
# for byte, next to the SDK's own checks; this gate uses its own copy (it also
# runs where no SDK exists) and refuses a checkout whose SDK copy differs.
SDK_VALIDATOR = "agent_tools_compatibility.py"
SDK_VALIDATOR_COPY = "sdk/scripts/agent_tools_compatibility.py"
# The version tuples of the SDK's matrix, next to this gate: what an Engine-only
# checkout is checked against. Facts only; the matrix stays in the SDK.
PAIRS_FILE = "scripts/sdk-engine-pairs.json"
PAIRS_SCHEMA = "leanctx.sdk-engine-pairs/v1"
PAIRS_SOURCE = "sdk/contracts/agent-tools-compatibility-v1.json"
_VERSION = re.compile(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
ENGINE_SOURCE = "rust/crates/lean-ctx-server/src/agent_tools_cmd.rs"
_ENGINE_CONSTANTS = {
    "INTERFACE_VERSION": re.compile(r'^const INTERFACE_VERSION: &str = "([^"\n]+)";$', re.M),
    "SCHEMA_VERSION": re.compile(r"^const SCHEMA_VERSION: u32 = ([0-9]+);$", re.M),
    "TRANSPORT_VERSION": re.compile(r"^const TRANSPORT_VERSION: u32 = ([0-9]+);$", re.M),
}


def _compatibility():
    path = Path(__file__).with_name(SDK_VALIDATOR)
    spec = importlib.util.spec_from_file_location("agent_tools_compatibility", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module, path.read_bytes()


def render_pairs(pairs: list[tuple[str, int, int, str]]) -> bytes:
    """The pairs file for these tuples: sorted, one pair per line, stable bytes."""
    rows = ",\n".join("    " + json.dumps(list(pair)) for pair in sorted(pairs))
    head = json.dumps({"schema": PAIRS_SCHEMA, "source": PAIRS_SOURCE})[:-1]
    return f'{head}, "pairs": [\n{rows}\n]}}\n'.encode("utf-8")


def read_pairs(data: bytes) -> list[tuple[str, int, int, str]]:
    """The tuples of a pairs file; anything but the exact rendered form raises."""
    document = json.loads(data.decode("utf-8"))
    if not isinstance(document, dict) or set(document) != {"schema", "source", "pairs"}:
        raise ValueError(f"{PAIRS_FILE}: wrong top-level fields")
    if document["schema"] != PAIRS_SCHEMA or document["source"] != PAIRS_SOURCE:
        raise ValueError(f"{PAIRS_FILE}: unsupported schema or source")
    pairs = []
    for row in document["pairs"] if isinstance(document["pairs"], list) else [None]:
        if (
            not isinstance(row, list)
            or len(row) != 4
            or not all(isinstance(row[i], str) and _VERSION.fullmatch(row[i]) for i in (0, 3))
            or not all(type(row[i]) is int and row[i] > 0 for i in (1, 2))
        ):
            raise ValueError(f"{PAIRS_FILE}: a pair is not (interface, schema, transport, engine)")
        pairs.append(tuple(row))
    if not pairs or render_pairs(pairs) != data or len(set(pairs)) != len(pairs):
        raise ValueError(f"{PAIRS_FILE}: not in canonical form; regenerate it with --write-pairs")
    return pairs


def write_pairs(root: Path) -> Path:
    """Regenerate the pairs file from the SDK matrix of this checkout."""
    compatibility, _ = _compatibility()
    matrix = root / "sdk" / compatibility.MATRIX
    pairs = compatibility.matrix_pairs(
        compatibility.strict_json(matrix.read_text(encoding="utf-8"), "compatibility matrix")
    )
    target = root / PAIRS_FILE
    target.write_bytes(render_pairs(pairs))
    return target


def _engine_pair(root: Path, engine: str) -> tuple[str, int, int, str]:
    """The pair the Engine source speaks: its Agent Tools constants and version."""
    source = (root / ENGINE_SOURCE).read_text(encoding="utf-8")
    values = []
    for name, pattern in _ENGINE_CONSTANTS.items():
        found = pattern.findall(source)
        if len(found) != 1:
            raise ValueError(f"Engine must declare {name} exactly once in {ENGINE_SOURCE}")
        values.append(found[0])
    return (values[0], int(values[1]), int(values[2]), engine)


def verify(root: Path) -> dict:
    manifest = tomllib.loads((root / "rust/Cargo.toml").read_text(encoding="utf-8"))
    engine = manifest["package"]["version"]
    workflow = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
    if ENGINE_GATE not in workflow:
        raise ValueError("release workflow must run the Engine's own Agent Tools gate")
    # The workflow is the same file in every checkout, so its rules hold in
    # every checkout: no external SDK repository, the colocated SDK check named.
    if "repository: Thinkery-AG/leanctx-sdk" in workflow or "sdk-agent-tools" in workflow:
        raise ValueError("release workflow still uses an external SDK checkout")
    if "PYTHONPATH=sdk/src" not in workflow or "sdk/scripts/verify_agent_context_e2e.py" not in workflow:
        raise ValueError("release workflow must verify the SDK in the same checkout")
    # The Apache host export withholds `sdk/` together with `ee/`. There is no
    # SDK to couple there, but the pair it builds still has to be one the SDK
    # admits: before 3.12.8 nothing said so, and releases outran the SDK.
    # A checkout that carries commercial sources without the SDK is incomplete,
    # not Engine-only, and stays a failure (the read below raises).
    compatibility, validator = _compatibility()
    built = _engine_pair(root, engine)
    facts = (root / PAIRS_FILE).read_bytes()
    admitted = read_pairs(facts)
    if not (root / "sdk").exists() and not (root / "ee").exists():
        if built not in admitted:
            raise ValueError(
                f"the SDK matrix does not admit the pair this Engine builds {built}; "
                "pair the SDK first (sdk/scripts/run_pair_evidence.py)"
            )
        return {
            "schema_version": "leanctx.sdk-engine-coupling/v2",
            "engine_version": engine,
            "engine_pair": list(built),
            "pairs_file": PAIRS_FILE,
            "pairs_file_sha256": hashlib.sha256(facts).hexdigest(),
            "sdk_source": None,
            "same_checkout": False,
            "coupled": False,
            "engine_only": True,
        }
    source = (root / SDK_CONSTANT_PATH).read_bytes()
    values = []
    for node in ast.parse(source).body:
        if isinstance(node, ast.Assign) and any(
            isinstance(target, ast.Name) and target.id == SDK_CONSTANT_NAME
            for target in node.targets
        ):
            if not isinstance(node.value, ast.Constant) or not isinstance(node.value.value, str):
                raise ValueError("SDK Engine version must be a literal string")
            values.append(node.value.value)
    if len(values) != 1:
        raise ValueError("SDK must declare exactly one Engine version constant")
    if values[0] != engine:
        raise ValueError(f"SDK requires Engine {values[0]}, but the checkout builds {engine}")
    # The constant is the pair kept from before the matrix; what a hello is
    # accepted for is the matrix. The whole pair this checkout builds — the
    # interface, schema and transport the contract speaks with this Engine
    # version — has to be a row of a valid matrix that all six packages
    # mirror. An Engine version that merely appears in some row is not that.
    if (root / SDK_VALIDATOR_COPY).read_bytes() != validator:
        raise ValueError("SDK compatibility validator differs from the release gate's copy")
    checked = compatibility.check(root / "sdk", engine_version=engine)
    matrix = root / "sdk" / compatibility.MATRIX
    if [list(pair) for pair in admitted] != checked["pairs"]:
        raise ValueError(
            f"{PAIRS_FILE} differs from the pairs of sdk/{compatibility.MATRIX}; "
            "run scripts/check-sdk-engine-coupling.py --write-pairs"
        )
    if tuple(checked["built_pair"]) != built:
        raise ValueError(
            f"the SDK contract speaks {tuple(checked['built_pair'])}, the Engine source {built}"
        )
    return {
        "sdk_matrix": f"sdk/{compatibility.MATRIX}",
        "sdk_matrix_sha256": hashlib.sha256(matrix.read_bytes()).hexdigest(),
        "sdk_validator_sha256": hashlib.sha256(validator).hexdigest(),
        "pairs_file": PAIRS_FILE,
        "pairs_file_sha256": hashlib.sha256(facts).hexdigest(),
        "sdk_admitted_pairs": checked["pairs"],
        "sdk_built_pair": checked["built_pair"],
        "schema_version": "leanctx.sdk-engine-coupling/v2",
        "engine_version": engine,
        "sdk_source": SDK_CONSTANT_PATH,
        "sdk_source_sha256": hashlib.sha256(source).hexdigest(),
        "sdk_supported_engine_version": values[0],
        "same_checkout": True,
        "coupled": True,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", action="store_true")
    parser.add_argument(
        "--write-pairs",
        action="store_true",
        help=f"regenerate {PAIRS_FILE} from the SDK matrix, then check",
    )
    args = parser.parse_args(argv)
    try:
        if args.write_pairs:
            print(f"wrote {write_pairs(ROOT).relative_to(ROOT)}", file=sys.stderr)
        report = verify(ROOT)
    except (OSError, ValueError, SyntaxError, KeyError, TypeError) as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    if args.json:
        print(json.dumps(report, sort_keys=True))
    elif report.get("engine_only"):
        print(f"OK: Engine-only checkout {report['engine_version']} (no SDK, no commercial sources); "
              f"{PAIRS_FILE} admits its pair {tuple(report['engine_pair'])}")
    else:
        print(f"OK: colocated SDK and Engine agree on {report['engine_version']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
