#!/usr/bin/env python3
"""llm-mcp run_symbol_tests without the code generator.

llm-mcp is built with --no-default-features (no inkwell, no LLVM) and runs
tests through the llmlang compiler (`llmlang test --format json`). Usage:

    tests/run_mcp_symbol_tests.py <llm-mcp binary> <llmlang binary>
"""
import json
import os
import subprocess
import sys
import tempfile

MCP, COMPILER = sys.argv[1], os.path.abspath(sys.argv[2])
failures = []


class Server:
    def __init__(self, env_extra, extra_args=None):
        env = dict(os.environ)
        env.update(env_extra)
        cmd = [MCP] + list(extra_args or [])
        self.proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.DEVNULL, text=True, env=env)
        self.next_id = 0
        self.rpc("initialize", {"protocolVersion": "2024-11-05", "capabilities": {},
                                "clientInfo": {"name": "test", "version": "1.0"}})
        self.notify("notifications/initialized")

    def notify(self, method):
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "method": method}) + "\n")
        self.proc.stdin.flush()

    def rpc(self, method, params):
        self.next_id += 1
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.next_id, "method": method,
                                          "params": params}) + "\n")
        self.proc.stdin.flush()
        return json.loads(self.proc.stdout.readline())

    def call_tool(self, name, arguments):
        return self.rpc("tools/call", {"name": name, "arguments": arguments})

    def run_tests(self, path):
        return self.call_tool("run_symbol_tests", {"path": path})

    def close(self):
        self.proc.stdin.close()
        self.proc.wait(timeout=10)


def report(resp):
    return json.loads(resp["result"]["content"][0]["text"])


def text_result(resp):
    return resp["result"]["content"][0]["text"]


def check(cond, msg):
    print(("ok   " if cond else "FAIL ") + msg)
    if not cond:
        failures.append(msg)


# #24: Immediate-EOF initialize stability (20x) and malformed JSON error (-32700).
eof_ok = True
init_msg = json.dumps({
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "eof", "version": "1"}},
}) + "\n"
for _ in range(20):
    p = subprocess.run([MCP], input=init_msg, text=True, capture_output=True, timeout=10)
    lines = [l for l in p.stdout.splitlines() if l.strip()]
    if p.returncode != 0 or len(lines) != 1 or json.loads(lines[0]).get("id") != 1:
        eof_ok = False
        break
check(eof_ok, "20x immediate-EOF initialize consistently flushes response and exits 0")

bad_p = subprocess.run([MCP], input="{bad json\n", text=True, capture_output=True, timeout=10)
bad_lines = [l for l in bad_p.stdout.splitlines() if l.strip()]
check(bad_p.returncode == 0 and len(bad_lines) == 1 and json.loads(bad_lines[0]).get("error", {}).get("code") == -32700,
      "malformed JSON returns -32700 Parse error")

srv = Server({"LLMLANG": COMPILER})
try:
    r = report(srv.run_tests("tests/harness/pass_suite.llm"))
    check(r["total"] > 0 and r["failed"] == 0 and r["failures"] == {}, f"passing suite reports no failures ({r['total']} tests)")

    r = report(srv.run_tests("tests/harness/fail_suite.llm"))
    by_symbol = {v["symbol"]: v for v in r["failures"].values()}
    check(r["failed"] == 2 and set(by_symbol) == {"test_expected_failure", "test_missing_data"},
          f"failing suite reports exactly the two failing tests ({sorted(by_symbol)})")
    check(by_symbol.get("test_expected_failure", {}).get("panic_message") == "Expected failure",
          "failure carries the panic message")
    check(all(len(fp) == 64 for fp in r["failures"]), "failures are keyed by 64-hex AST fingerprints")
    passed = [t["name"] for t in r["results"] if t["passed"]]
    check(passed == ["test_isolated_env"], f"isolation test passes after failures ({passed})")

    resp = srv.run_tests("tests/harness/malformed.llm")
    check("error" in resp and "E019" in json.dumps(resp), "malformed test metadata is an E019 error")

    resp = srv.run_tests("tests/harness/does_not_exist.llm")
    check("error" in resp and "does_not_exist" in json.dumps(resp), "missing file is an error naming it")

    # #21: Component lib/ auto-resolution on real component-using file + diagnostics.
    if os.path.exists("tests/integration/e2e/payables.llm"):
        idx_resp = srv.call_tool("analyze_codebase", {"path": "tests/integration/e2e/payables.llm"})
        check("Indexed" in text_result(idx_resp) and "Skipped" not in text_result(idx_resp),
              "analyze_codebase auto-resolves lib/ imports for payables.llm")
        diag_resp = srv.call_tool("get_diagnostics", {"path": "tests/integration/e2e/payables.llm"})
        check(text_result(diag_resp) == "No errors found",
              f"get_diagnostics succeeds on payables.llm ({text_result(diag_resp)})")

    # #22, #23, #25: Doc comments, compact .llm get_definition, span-spliced patch_symbol & create.
    with tempfile.TemporaryDirectory() as td:
        sample = os.path.join(td, "mod.llm")
        with open(sample, "w") as f:
            f.write(
                "// Keep top comment\n\n"
                "// Doubles n.\n"
                ": dbl:int n:int\n"
                "    * $ n 2 // inline comment\n\n"
                "// Adds two ints.\n"
                ": add2:int a:int b:int\n"
                "    + $ a $ b\n"
            )
        escaped_resp = srv.call_tool("analyze_codebase", {"path": sample})
        check("error" in escaped_resp and "escapes" in json.dumps(escaped_resp),
              "default llm-mcp confines paths to cwd and rejects temp dir escape")

        td_srv = Server({"LLMLANG": COMPILER}, extra_args=["--root", td])
        try:
            td_srv.call_tool("analyze_codebase", {"path": sample})
            sym_text = text_result(td_srv.call_tool("search_symbols", {"query": "add2"}))
            check("Adds two ints." in sym_text and ": add2:int" in sym_text,
                  "search_symbols returns signature and doc summary")
            def_text = text_result(td_srv.call_tool("get_definition", {"name": "add2", "path": sample}))
            check("Doc: Adds two ints." in def_text and "+ $ a $ b" in def_text and "BinaryOp" not in def_text,
                  "get_definition returns compact .llm source and doc")

            patch_resp = td_srv.call_tool("patch_symbol", {
                "symbol_name": "add2",
                "path": sample,
                "new_body_llm": "- $ a $ b",
            })
            check("Successfully patched" in text_result(patch_resp), "patch_symbol accepts new_body_llm")
            with open(sample) as f:
                updated = f.read()
            check("// Keep top comment" in updated and "// inline comment" in updated and "- $ a $ b" in updated,
                  "span splicing preserves unrelated comments and functions")
        finally:
            td_srv.close()
finally:
    srv.close()

srv = Server({"LLMLANG": "/nonexistent/llmlang"})
try:
    resp = srv.run_tests("tests/harness/pass_suite.llm")
    check("error" in resp and "LLMLANG" in json.dumps(resp), "missing compiler says to set LLMLANG")
finally:
    srv.close()

sys.exit(1 if failures else 0)
