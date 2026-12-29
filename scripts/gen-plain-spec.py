#!/usr/bin/env python3
"""Generate token-efficient plain-text copies of the llmlang spec for models.

Strips Markdown bold markers and inline backticks around plain words/identifiers/
types/paths while preserving backticks around punctuation operators (e.g. `.`,
`$`, `>`, `?`, `^`, `(`, `)`, `!`, `"`, `=`, `<`, `%`, `💰`) and multi-token
code expressions so llmlang syntax remains unambiguous.

Usage:
    python3 scripts/gen-plain-spec.py          # regenerate all .txt copies
    python3 scripts/gen-plain-spec.py --check  # fail if any .txt is missing or stale
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

SPEC_PAIRS: list[tuple[Path, Path]] = [
    (ROOT / "LLM_SPEC.md", ROOT / "LLM_SPEC.txt"),
    (ROOT / "docs/spec/http.md", ROOT / "docs/spec/http.txt"),
    (ROOT / "docs/spec/databases.md", ROOT / "docs/spec/databases.txt"),
    (ROOT / "docs/spec/concurrency.md", ROOT / "docs/spec/concurrency.txt"),
]

# Plain identifier, type, error code, path, or simple token where dropping
# backticks introduces zero ambiguity with llmlang punctuation.
PLAIN_CODE_RE = re.compile(r"^[A-Za-z0-9_./<>:-]+$")
# Module signature entry in tables, e.g. `dir_open 1 -> handle path:str`
MOD_SIG_RE = re.compile(r"^[a-zA-Z_][a-zA-Z0-9_]* \d+ -> [a-zA-Z0-9_ :<>-]+$")

# Single-character or punctuation-only operator tokens MUST keep backticks.
KEEP_EXACT = {
    ".", ",", ":", ";", "!", "?", "$", ">", "<", "=", "+", "-", "*", "/", "%",
    "&", "|", "^", "~", "#", "@", "`", "(", ")", '"', "💰",
}

BOLD_RE = re.compile(r"\*\*([^*]+)\*\*")
LINK_RE = re.compile(r"\[([^\]]+)\]\(([^)]+)\)")
# Match inline code spans (single backticks; double-backtick spans like `` ` `` are kept).
INLINE_CODE_RE = re.compile(r"(?<!`)`([^`\n]+)`(?!`)")


def should_strip_backticks(inner: str) -> bool:
    if not inner or inner in KEEP_EXACT:
        return False
    # Already delimited by double quotes or JSON braces/brackets
    if len(inner) >= 2 and (
        (inner[0] == '"' and inner[-1] == '"')
        or (inner[0] == "{" and inner[-1] == "}")
        or (inner[0] == "[" and inner[-1] == "]")
    ):
        return True
    # Module table signature entries: `sym arity -> ret params...`
    if MOD_SIG_RE.match(inner):
        return True
    # Negative numeric literals like `-1` or `-2.5`, or file extensions like `.llmi`
    if re.match(r"^-[0-9]+(\.[0-9]+)?$", inner) or re.match(r"^\.[A-Za-z0-9_]+$", inner):
        return True
    # Keep backticks around operators or expressions starting with punctuation
    if inner[0] in "-+*/%$><=~!?:.#@^()\"'`💰":
        return False
    # Keep backticks around multi-token llmlang expressions (contain spaces)
    if " " in inner:
        return False
    # Strip backticks for plain identifiers, types, error codes, paths, module names
    return bool(PLAIN_CODE_RE.match(inner))


def transform_line(line: str) -> str:
    # Normalize markdown table separator rows to compact form
    if re.match(r"^\|\s*:?---", line):
        return ""
    # Replace markdown links [text](url) -> text (url) if different, else text
    def repl_link(m: re.Match[str]) -> str:
        text, url = m.group(1), m.group(2)
        clean_url = url.lstrip("./")
        if text == url or text == clean_url:
            return text
        return f"{text} ({url})"

    line = LINK_RE.sub(repl_link, line)
    line = BOLD_RE.sub(r"\1", line)

    def repl_code(m: re.Match[str]) -> str:
        inner = m.group(1)
        if should_strip_backticks(inner):
            return inner
        return m.group(0)

    line = INLINE_CODE_RE.sub(repl_code, line)
    return line


def render_plain(md_text: str) -> str:
    out_lines: list[str] = []
    in_fence = False
    for raw_line in md_text.splitlines():
        stripped = raw_line.strip()
        if stripped.startswith("```"):
            in_fence = not in_fence
            out_lines.append(raw_line)
            continue
        if in_fence:
            out_lines.append(raw_line)
            continue
        transformed = transform_line(raw_line)
        if transformed == "" and raw_line.strip().startswith("|"):
            # Drop markdown table alignment separator row
            continue
        out_lines.append(transformed)
    return "\n".join(out_lines) + "\n"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        help="Check that generated .txt copies are up to date without writing.",
    )
    args = parser.parse_args()

    stale: list[Path] = []
    for src, dst in SPEC_PAIRS:
        if not src.is_file():
            print(f"ERROR: missing source spec: {src.relative_to(ROOT)}", file=sys.stderr)
            return 2
        expected = render_plain(src.read_text(encoding="utf-8"))
        if args.check:
            if not dst.is_file() or dst.read_text(encoding="utf-8") != expected:
                stale.append(dst)
        else:
            dst.write_text(expected, encoding="utf-8")

    if args.check:
        if stale:
            print("ERROR: plain-text spec copies are out of date:", file=sys.stderr)
            for p in stale:
                print(f"  - {p.relative_to(ROOT)}", file=sys.stderr)
            print("Run: python3 scripts/gen-plain-spec.py", file=sys.stderr)
            return 1
        print(f"OK: {len(SPEC_PAIRS)} plain-text spec copies are up to date.")
    else:
        for src, dst in SPEC_PAIRS:
            md_sz = src.stat().st_size
            txt_sz = dst.stat().st_size
            saved = md_sz - txt_sz
            pct = (saved * 100.0 / md_sz) if md_sz else 0.0
            print(f"Generated {dst.relative_to(ROOT)} ({txt_sz} B, -{saved} B / -{pct:.1f}%)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
