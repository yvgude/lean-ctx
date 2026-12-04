#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Find private Rust helpers that are only used under a `#[cfg(...)]` they do not carry.

A helper like `fn routed_shell(...)` with no cfg, whose only callers sit inside
`#[cfg(unix)]` items, is dead code on Windows: the Windows build fails with
`-D dead-code` although every macOS/Linux check is green (3.12.12, 47a6435c28). The
fix is to give the helper the same cfg. This check finds the pattern without a
compile, per file:

* a `fn NAME` that is not `pub`, not a test, not in a trait or `impl Trait for`;
* NAME appears nowhere in another .rs file of the same crate (a child module could
  call it through `super::`);
* every other use of NAME in the file sits inside one and the same `#[cfg(P)]` item,
  P a platform or test predicate (unix, windows, target_*, test), and the helper
  itself has no cfg of its own and is not inside a `#[cfg(P)]` item or a module
  declared under one (`#[cfg(P)] mod x;`). Feature gates are out of scope.

Usage: scripts/check-cfg-gated-helpers.py [--base REV | --all | FILE...]
Default: the .rs files changed since the merge base with origin/main. Exit 1 on findings.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

CFG_ATTR = re.compile(r"#(!?)\[cfg\(")
FN_DEF = re.compile(r"\bfn\s+([A-Za-z_]\w*)")
IMPL_OR_TRAIT = re.compile(r"\b(?:impl\b[^{;]*\bfor\b|trait\s+\w)[^{;]*\{")
TEST_ATTR = re.compile(r"#\[(?:[\w:]+::)?(?:test|bench)\b")
ALLOW_DEAD = re.compile(r"\ballow\([^)]*\bdead_code\b")
ATTR_OPEN = re.compile(r"#!?\[")
SQUARE = re.compile(r"[\[\]]")


def attribute_index(text: str) -> dict[int, int]:
    """end offset -> start offset of every attribute."""
    index = {}
    for m in ATTR_OPEN.finditer(text):
        depth = 0
        for t in SQUARE.finditer(text, m.end() - 1):
            depth += 1 if t.group(0) == "[" else -1
            if depth == 0:
                index[t.end()] = m.start()
                break
    return index


def attributes_before(text: str, attrs: dict[int, int], pos: int) -> int:
    """Start offset of the attribute block directly in front of the item at `pos`."""
    k = pos
    while True:
        j = k
        while j > 0 and text[j - 1].isspace():
            j -= 1
        if j not in attrs:
            return k
        k = attrs[j]


LITERAL = re.compile(
    r"//[^\n]*"
    r"|/\*"
    r"|(?<![\w])b?r(#*)\""
    r"|b?\"(?:\\.|[^\"\\])*\""
    r"|'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^\\'\n])'",
    re.S)
BLOCK_COMMENT = re.compile(r"/\*|\*/")
BRACES = re.compile(r"[{}]")


def blank_comments_and_strings(src: str) -> str:
    """Same length and line structure, with comments and string/char literals as spaces."""
    parts, pos, n = [], 0, len(src)
    while True:
        m = LITERAL.search(src, pos)
        if not m:
            break
        start, end = m.start(), m.end()
        if m.group(0) == "/*":
            depth = 1
            for t in BLOCK_COMMENT.finditer(src, end):
                depth += 1 if t.group(0) == "/*" else -1
                if depth == 0:
                    end = t.end()
                    break
            else:
                end = n
        elif m.group(1) is not None:
            close = src.find('"' + m.group(1), end)
            end = n if close < 0 else close + 1 + len(m.group(1))
        parts.append(src[pos:start])
        parts.append(re.sub(r"[^\n]", " ", src[start:end]))
        pos = end
    parts.append(src[pos:])
    return "".join(parts)


def match_brace(text: str, open_at: int) -> int:
    depth = 0
    for t in BRACES.finditer(text, open_at):
        depth += 1 if t.group(0) == "{" else -1
        if depth == 0:
            return t.end()
    return len(text)


def item_end(text: str, start: int) -> int:
    """End of the item or statement starting at `start` (after its attributes)."""
    k = start
    while True:
        m = re.compile(r"\s*#\[").match(text, k)
        if not m:
            break
        depth, k = 1, m.end()
        while k < len(text) and depth:
            depth += {"[": 1, "]": -1}.get(text[k], 0)
            k += 1
    depth = 0
    for j in range(k, len(text)):
        ch = text[j]
        if ch in "([":
            depth += 1
        elif ch in ")]":
            depth -= 1
        elif ch == ";" and depth <= 0:
            return j + 1
        elif ch == "}" and depth <= 0:
            return j  # a tail expression: the enclosing block closes
        elif ch == "{" and depth <= 0:
            return match_brace(text, j)
    return len(text)


PLATFORM_OR_TEST = re.compile(r"\b(?:unix|windows|target_\w+|test)\b")


def cfg_spans(text: str, src: str) -> list[tuple[int, int, str]]:
    """(start, end, predicate) of every item gated by a platform or test cfg."""
    spans = []
    for m in CFG_ATTR.finditer(text):
        depth, k = 1, m.end()
        while k < len(text) and depth:
            depth += {"(": 1, ")": -1}.get(text[k], 0)
            k += 1
        predicate = re.sub(r"\s+", "", src[m.end():k - 1])
        if not PLATFORM_OR_TEST.search(text[m.end():k - 1]):
            continue
        close = text.find("]", k)
        if close < 0:
            continue
        if m.group(1):
            spans.append((0, len(text), predicate))  # inner attribute: the whole file
        else:
            spans.append((m.start(), item_end(text, close + 1), predicate))
    return spans


def gates_at(spans: list[tuple[int, int, str]], pos: int) -> set[str]:
    return {p for a, b, p in spans if a <= pos < b}


IDENT = re.compile(r"[A-Za-z_]\w*")


MOD_DECL = re.compile(r"\bmod\s+([A-Za-z_]\w*)\s*;")
PATH_ATTR = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"')


def module_declarations(path: Path, src: str, text: str) -> list[tuple[Path, set[str]]]:
    """(declared file, platform/test gates of the declaration) of every `mod x;` here."""
    if not MOD_DECL.search(text):
        return []
    spans, attrs, out = cfg_spans(text, src), attribute_index(text), []
    mod_rs = path.name in ("mod.rs", "lib.rs", "main.rs")
    for m in MOD_DECL.finditer(text):
        line_start = text.rfind("\n", 0, m.start()) + 1
        item = line_start + len(text[line_start:m.start()]) - len(text[line_start:m.start()].lstrip())
        explicit = PATH_ATTR.search(src[attributes_before(text, attrs, item):m.start()])
        gates = gates_at(spans, m.start())
        if explicit:
            out.append(((path.parent / explicit.group(1)).resolve(), gates))
        else:
            base = path.parent if mod_rs else path.parent / path.stem
            for target in (base / f"{m.group(1)}.rs", base / m.group(1) / "mod.rs"):
                out.append((target.resolve(), gates))
    return out


def check_file(path: Path, used_elsewhere, outer: set[str]) -> list[str]:
    src = path.read_text(encoding="utf-8", errors="replace")
    text = blank_comments_and_strings(src)
    spans = cfg_spans(text, src)
    excluded = [(m.start(), match_brace(text, m.end() - 1)) for m in IMPL_OR_TRAIT.finditer(text)]
    attrs = attribute_index(text)
    definitions: dict[str, int] = {}
    for m in FN_DEF.finditer(text):
        definitions[m.group(1)] = definitions.get(m.group(1), 0) + 1
    findings = []
    for m in FN_DEF.finditer(text):
        name, at = m.group(1), m.start()
        line_start = text.rfind("\n", 0, at) + 1
        prefix = text[line_start:at]
        if ("pub" in prefix or name == "main" or definitions[name] > 1
                or any(a <= at < b for a, b in excluded)):
            continue  # exported, an entry point, cfg alternatives, or a trait method
        block = text[attributes_before(text, attrs, line_start + len(prefix) - len(prefix.lstrip())):at]
        if TEST_ATTR.search(block) or ALLOW_DEAD.search(block) or CFG_ATTR.search(block):
            continue  # a test, an allowed one, or a helper that already has its own cfg
        uses = [u.start() for u in re.finditer(rf"\b{re.escape(name)}\b", text) if u.start() != m.start(1)]
        if not uses or used_elsewhere(name):
            continue
        if re.search(rf'"(?:[\w:]*::)?{re.escape(name)}"', src):
            continue  # also named in a string, e.g. #[serde(default = "name")]
        common = set.intersection(*(gates_at(spans, u) for u in uses))
        missing = common - gates_at(spans, at) - outer
        if missing:
            line = src.count("\n", 0, at) + 1
            findings.append(f"{path}:{line}: fn {name} is only used under #[cfg({sorted(missing)[0]})] "
                            f"but has no such cfg; dead code where it is false (add the cfg)")
    return findings


def crate_root(path: Path) -> Path:
    for parent in path.resolve().parents:
        if (parent / "Cargo.toml").is_file():
            return parent
    return path.resolve().parent


def changed_files(root: Path, base: str | None) -> list[Path]:
    if base is None:
        for ref in ("origin/main", "main"):
            probe = subprocess.run(["git", "-C", str(root), "merge-base", "HEAD", ref],
                                   capture_output=True, text=True)
            if probe.returncode == 0:
                base = probe.stdout.strip()
                break
        else:
            raise SystemExit("check-cfg-gated-helpers: no origin/main to diff against; pass --base")
    names = subprocess.run(["git", "-C", str(root), "diff", "--name-only", "--diff-filter=AMR", base, "--", "*.rs"],
                           check=True, capture_output=True, text=True).stdout.split()
    return [root / n for n in names if (root / n).is_file()]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--base", help="diff base (default: merge base with origin/main)")
    parser.add_argument("--all", action="store_true", help="scan every tracked .rs file")
    parser.add_argument("files", nargs="*", type=Path)
    opts = parser.parse_args()
    root = Path(subprocess.run(["git", "rev-parse", "--show-toplevel"], check=True, capture_output=True,
                               text=True).stdout.strip())
    if opts.files:
        files = opts.files
    elif opts.all:
        listed = subprocess.run(["git", "-C", str(root), "ls-files", "*.rs"], check=True,
                                capture_output=True, text=True).stdout.split()
        files = [root / n for n in listed]
    else:
        files = changed_files(root, opts.base)

    # Per crate: identifier -> the files that mention it (comments and strings blanked),
    # and declared file -> (declaring file, gates of its `mod x;`).
    crate_index: dict[Path, dict[str, set[Path]]] = {}
    declared_by: dict[Path, tuple[Path, set[str]]] = {}

    def inherited(file: Path, depth: int = 0) -> set[str]:
        if file not in declared_by or depth > 32:
            return set()
        parent, gates = declared_by[file]
        return gates | inherited(parent, depth + 1)

    findings = []
    for path in files:
        crate = crate_root(path)
        if crate not in crate_index:
            index: dict[str, set[Path]] = {}
            for f in crate.rglob("*.rs"):
                if f.relative_to(crate).parts[:1] == ("target",):
                    continue
                src = f.read_text(encoding="utf-8", errors="replace")
                text = blank_comments_and_strings(src)
                for ident in set(IDENT.findall(text)):
                    index.setdefault(ident, set()).add(f.resolve())
                for target, gates in module_declarations(f.resolve(), src, text):
                    declared_by.setdefault(target, (f.resolve(), gates))
            crate_index[crate] = index
        me, index = path.resolve(), crate_index[crate]
        findings += check_file(path, lambda name: bool(index.get(name, set()) - {me}), inherited(me))
    for finding in findings:
        print(finding)
    print(f"check-cfg-gated-helpers: {len(files)} file(s), {len(findings)} finding(s)", file=sys.stderr)
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())
