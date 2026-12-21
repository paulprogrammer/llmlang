#!/usr/bin/env bash
# Verifies panic-unwinding lock & ABI invariants (SPEC-panic-unwinding.md §5–§6):
# 1. No C runtime function in src/runtime/*.c holds a pthread mutex/rwlock across
#    a call into generated code (work.fn, fn_ptr, body, fallback,
#    llm_http_server_accept, llm_http_server_respond).
# 2. Every Rust function in lib/ that invokes a generated llmlang callback
#    is declared `extern "C-unwind"` with no lock guard held across the call.
# Also includes a built-in negative self-test so regressions in this checker fail loudly.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

python3 - "$ROOT" <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])

CALLBACK_RE_C = re.compile(
    r"\b(?:work\.fn|body|fallback|llm_http_server_accept|llm_http_server_respond)\s*\("
    r"|\*\s*fn_ptr\s*\)\s*\("
)
LOCK_RE_C = re.compile(
    r"\bpthread_(?:mutex|rwlock)_(?:rd|wr|try(?:rd|wr)?)?lock\s*\(\s*([^)]+?)\s*\)"
)
UNLOCK_RE_C = re.compile(
    r"\bpthread_(?:mutex|rwlock)_unlock\s*\(\s*([^)]+?)\s*\)"
)


def strip_c_comments_and_strings(text: str) -> str:
    out = []
    i = 0
    n = len(text)
    in_line = False
    in_block = False
    quote = None
    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if in_line:
            if c == "\n":
                in_line = False
                out.append("\n")
            else:
                out.append(" ")
            i += 1
        elif in_block:
            if c == "*" and nxt == "/":
                in_block = False
                out.extend((" ", " "))
                i += 2
            elif c == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
        elif quote is not None:
            if c == "\\":
                out.extend((" ", " " if nxt != "\n" else "\n"))
                i += 2
            elif c == quote:
                quote = None
                out.append(" ")
                i += 1
            elif c == "\n":
                quote = None
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
        else:
            if c == "/" and nxt == "/":
                in_line = True
                out.extend((" ", " "))
                i += 2
            elif c == "/" and nxt == "*":
                in_block = True
                out.extend((" ", " "))
                i += 2
            elif c in ('"', "'"):
                quote = c
                out.append(" ")
                i += 1
            elif c == "#":
                # Keep line structure across preprocessor directives
                out.append(" ")
                i += 1
            else:
                out.append(c)
                i += 1
    return "".join(out)


def find_c_lock_violations(filename: str, src: str) -> list[str]:
    clean = strip_c_comments_and_strings(src)
    violations = []

    # Tokenize into statements / braces while tracking line numbers.
    # For each brace depth / function, track the conservative set of held locks
    # at each statement sequentially, respecting early-return blocks (`if (...) { ... return ...; }`).
    lines = clean.splitlines()
    # Build (line_no, text) flat stream by braces for simple intra-function analysis:
    # We find every function definition at depth 0 (`... (...) { ... }`) and walk its tokens.
    pos = 0
    n = len(clean)
    line_at = [1] * (n + 1)
    ln = 1
    for idx, ch in enumerate(clean):
        line_at[idx] = ln
        if ch == "\n":
            ln += 1
    line_at[n] = ln

    def match_paren(s: str, start: int) -> int:
        depth = 0
        j = start
        while j < len(s):
            if s[j] == "(":
                depth += 1
            elif s[j] == ")":
                depth -= 1
                if depth == 0:
                    return j
            j += 1
        return -1

    def analyze_block(s: str, start: int, end: int, held: set[str]) -> tuple[set[str], bool]:
        """Returns (exit_held_locks, always_terminates)."""
        cur = set(held)
        terminated = False
        i = start
        stmt_start = start

        def check_stmt(frag: str, frag_pos: int):
            for m in CALLBACK_RE_C.finditer(frag):
                if cur:
                    cb_line = line_at[frag_pos + m.start()]
                    violations.append(
                        f"{filename}:{cb_line}: held lock(s) {sorted(cur)} across callback `{m.group(0).strip()}`"
                    )
            for m in LOCK_RE_C.finditer(frag):
                cur.add(" ".join(m.group(1).split()))
            for m in UNLOCK_RE_C.finditer(frag):
                cur.discard(" ".join(m.group(1).split()))

        while i < end:
            ch = s[i]
            if ch == "{":
                check_stmt(s[stmt_start:i], stmt_start)
                # Find matching '}'
                depth = 1
                j = i + 1
                while j < end and depth > 0:
                    if s[j] == "{":
                        depth += 1
                    elif s[j] == "}":
                        depth -= 1
                    j += 1
                block_end = j - 1
                # Look back to see if this was `if (...) { ... }` or `else { ... }`
                prefix = s[stmt_start:i].strip()
                is_if = prefix.startswith("if") or prefix.endswith(")") and re.search(r"\bif\s*\(", prefix)
                is_else = prefix.startswith("else") or re.search(r"\belse\s*$", prefix)
                after_block, block_term = analyze_block(s, i + 1, block_end, set(cur))
                if not is_if and not is_else:
                    # Unconditional block / loop body
                    cur = after_block
                    if block_term and not re.search(r"\b(while|for)\b", prefix):
                        terminated = True
                else:
                    # Conditional branch: check if followed by `else`
                    k = j
                    while k < end and s[k].isspace():
                        k += 1
                    if is_if and s[k:k+4] == "else" and (k + 4 == end or not s[k+4].isalnum()):
                        cur_before_if = set(cur)
                        # Wait until else resolves; stash on next iteration? Handle inline:
                        ek = k + 4
                        while ek < end and s[ek].isspace():
                            ek += 1
                        if ek < end and s[ek] == "{":
                            d2 = 1
                            ej = ek + 1
                            while ej < end and d2 > 0:
                                if s[ej] == "{":
                                    d2 += 1
                                elif s[ej] == "}":
                                    d2 -= 1
                                ej += 1
                            else_after, else_term = analyze_block(s, ek + 1, ej - 1, set(cur_before_if))
                            if block_term and else_term:
                                cur = set()
                                terminated = True
                            elif block_term:
                                cur = else_after
                            elif else_term:
                                cur = after_block
                            else:
                                cur = after_block | else_after
                            i = ej
                            stmt_start = i
                            continue
                    # Standalone `if (...) { ... }` without `{` else block
                    if not block_term:
                        cur = cur | after_block
                i = j
                stmt_start = i
            elif ch == ";":
                frag = s[stmt_start:i]
                check_stmt(frag, stmt_start)
                if re.search(r"\b(return|exit|break|continue)\b", frag) and not re.match(r"^\s*if\b", frag):
                    terminated = True
                    cur = set()
                i += 1
                stmt_start = i
            else:
                i += 1
        if stmt_start < end:
            check_stmt(s[stmt_start:end], stmt_start)
        return cur, terminated

    # Walk top-level `{ ... }` blocks (function bodies)
    i = 0
    while i < n:
        if clean[i] == "{":
            depth = 1
            j = i + 1
            while j < n and depth > 0:
                if clean[j] == "{":
                    depth += 1
                elif clean[j] == "}":
                    depth -= 1
                j += 1
            analyze_block(clean, i + 1, j - 1, set())
            i = j
        else:
            i += 1

    return violations


# 1. Self-test C analyzer on synthetic lock-across-callback hazard
bad_c = """
void bad_worker(pthread_mutex_t* m, void* (*fn)(void*), void* arg) {
    pthread_mutex_lock(m);
    work.fn(arg);
    pthread_mutex_unlock(m);
}
"""
if not find_c_lock_violations("self_test.c", bad_c):
    print("[FAIL] unwind lock check: C self-test failed to detect held lock across callback")
    sys.exit(1)

# 2. Scan all src/runtime/*.c
c_files = sorted((root / "src" / "runtime").glob("*.c"))
all_c_violations = []
for cf in c_files:
    all_c_violations.extend(find_c_lock_violations(str(cf.relative_to(root)), cf.read_text()))

if all_c_violations:
    for v in all_c_violations:
        print(f"[FAIL] unwind lock check: {v}")
    sys.exit(1)


# 3. Scan Rust files under lib/ (excluding #[cfg(test)] modules)
def strip_rust_tests_and_comments(text: str) -> str:
    # Remove line and block comments (nested block comments in Rust) and strings
    out = []
    i = 0
    n = len(text)
    block_depth = 0
    in_line = False
    in_str = False
    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if in_line:
            if c == "\n":
                in_line = False
                out.append("\n")
            else:
                out.append(" ")
            i += 1
        elif block_depth > 0:
            if c == "/" and nxt == "*":
                block_depth += 1
                out.extend((" ", " "))
                i += 2
            elif c == "*" and nxt == "/":
                block_depth -= 1
                out.extend((" ", " "))
                i += 2
            elif c == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
        elif in_str:
            if c == "\\":
                out.extend((" ", " " if nxt != "\n" else "\n"))
                i += 2
            elif c == '"':
                in_str = False
                out.append(" ")
                i += 1
            elif c == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
        else:
            if c == "/" and nxt == "/":
                in_line = True
                out.extend((" ", " "))
                i += 2
            elif c == "/" and nxt == "*":
                block_depth = 1
                out.extend((" ", " "))
                i += 2
            elif c == '"':
                in_str = True
                out.append(" ")
                i += 1
            else:
                out.append(c)
                i += 1
    s = "".join(out)
    # Strip `#[cfg(test)] ... { ... }` modules cleanly
    res = list(s)
    for m in re.finditer(r"#\[\s*cfg\s*\(\s*test\s*\)\s*\]\s*(?:pub\s+)?mod\s+\w+\s*\{", s):
        start = m.start()
        brace = s.find("{", m.start())
        depth = 1
        j = brace + 1
        while j < len(s) and depth > 0:
            if s[j] == "{":
                depth += 1
            elif s[j] == "}":
                depth -= 1
            j += 1
        for k in range(start, j):
            if res[k] != "\n":
                res[k] = " "
    return "".join(res)


RUST_CALLBACK_CALL_RE = re.compile(
    r"\bdispatch\s*\(|\bhook\s*\(\s*req_ptr\b|\(\*\s*t\s*\)\s*\.\s*fn_\s*\)\s*\("
    r"|\b(?:fn_ptr|task_fn|reduce_fn|thunk_fn)\s*\("
)
RUST_FN_SIG_RE = re.compile(
    r"(?:pub(?:\s*\([^)]*\))?\s+)?(?:unsafe\s+)?(extern\s*(?:\S+)?\s*)?fn\s+(\w+)\s*\([^)]*\)[^{;]*\{",
    re.MULTILINE,
)

def check_rust_file(rel: str, src: str) -> list[str]:
    clean = strip_rust_tests_and_comments(src)
    errs = []
    # Disallow C-unwind in non-core crates outside lib/http and lib/tasks
    crate = rel.split("/")[1] if "/" in rel else rel
    if crate not in ("http", "tasks") and re.search(r'\bC-unwind\b|extern\s+"C-unwind"', src):
        errs.append(f"{rel}: unexpected C-unwind callback outside lib/http or lib/tasks")

    for m in RUST_FN_SIG_RE.finditer(clean):
        fn_name = m.group(2)
        sig_head = src[m.start():m.end()]
        brace = m.end() - 1
        depth = 1
        j = brace + 1
        while j < len(clean) and depth > 0:
            if clean[j] == "{":
                depth += 1
            elif clean[j] == "}":
                depth -= 1
            j += 1
        body = clean[brace + 1 : j - 1]
        if RUST_CALLBACK_CALL_RE.search(body):
            line_no = clean[: m.start()].count("\n") + 1
            if "C-unwind" not in sig_head:
                errs.append(
                    f"{rel}:{line_no}: `{fn_name}` calls generated code without `extern \"C-unwind\"`"
                )
            # Verify no .lock() / .read() / .write() guard is held before callback in same scope
            # Strip inner braced blocks that drop guards before callback? Any `.lock()` in same block before callback is flagged.
            for cm in RUST_CALLBACK_CALL_RE.finditer(body):
                prefix = body[: cm.start()]
                # Remove completed `{ ... }` sub-blocks in prefix so guards scoped in `{ ... }` don't count
                st = []
                keep = [True] * len(prefix)
                for idx, ch in enumerate(prefix):
                    if ch == "{":
                        st.append(idx)
                    elif ch == "}" and st:
                        lo = st.pop()
                        for k in range(lo, idx + 1):
                            keep[k] = False
                live_prefix = "".join(ch for idx, ch in enumerate(prefix) if keep[idx])
                if re.search(r"\.(?:lock|read|write)\s*\(", live_prefix):
                    errs.append(
                        f"{rel}:{line_no}: `{fn_name}` holds a lock guard across generated-code callback"
                    )
    return errs


bad_rust = '''
extern "C" fn bad_dispatch(dispatch: DispatchFn, req: c_long) -> c_long {
    let g = mu.lock().unwrap();
    dispatch(req)
}
'''
if len(check_rust_file("lib/http/bad.rs", bad_rust)) < 2:
    print("[FAIL] unwind lock check: Rust self-test failed to detect missing C-unwind + held lock")
    sys.exit(1)

rs_files = sorted((root / "lib").rglob("*.rs"))
rs_files = [f for f in rs_files if "/target/" not in str(f)]
all_rs_violations = []
for rf in rs_files:
    all_rs_violations.extend(check_rust_file(str(rf.relative_to(root)), rf.read_text()))

if all_rs_violations:
    for v in all_rs_violations:
        print(f"[FAIL] unwind lock check: {v}")
    sys.exit(1)

print(f"[PASS] unwind lock check ({len(c_files)} C runtime files, {len(rs_files)} Rust lib files clean)")
PY
