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

MCP, COMPILER = sys.argv[1], os.path.abspath(sys.argv[2])
failures = []


class Server:
    def __init__(self, env_extra):
        env = dict(os.environ)
        env.update(env_extra)
        self.proc = subprocess.Popen([MCP], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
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

    def run_tests(self, path):
        return self.rpc("tools/call", {"name": "run_symbol_tests", "arguments": {"path": path}})

    def close(self):
        self.proc.stdin.close()
        self.proc.wait(timeout=10)


def report(resp):
    return json.loads(resp["result"]["content"][0]["text"])


def check(cond, msg):
    print(("ok   " if cond else "FAIL ") + msg)
    if not cond:
        failures.append(msg)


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
finally:
    srv.close()

srv = Server({"LLMLANG": "/nonexistent/llmlang"})
try:
    resp = srv.run_tests("tests/harness/pass_suite.llm")
    check("error" in resp and "LLMLANG" in json.dumps(resp), "missing compiler says to set LLMLANG")
finally:
    srv.close()

sys.exit(1 if failures else 0)
