"""Route guards and request context (SPEC-guards.md) on a real server.

The server is tests/integration/guards/expense_api.llm: an internal expense
approval API behind an API-key guard, a tenant guard and a role guard.
"""
import concurrent.futures
import json
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from test_http_server import Server  # noqa: E402

BIN = os.environ.get("EXPENSE_API_BIN", "target/integration/guards")
KEY = "k3y-7f2c"
OK = {"x-api-key": KEY, "x-tenant": "acme", "x-caller": "payroll-sync"}


class Guards(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.srv = Server({"API_KEY": KEY, "TENANTS": "acme,initech"}, bin_path=BIN, port_var="APP_PORT")

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()

    def call(self, path, method="GET", **headers):
        status, hdrs, body = self.srv.get(path, method, b"", headers)
        return status, body.decode(), hdrs

    def problem(self, path, method="GET", **headers):
        status, body, hdrs = self.call(path, method, **headers)
        self.assertEqual(hdrs.get("Content-Type"), "application/problem+json", body)
        return status, json.loads(body), hdrs

    # --- allowed -------------------------------------------------------------

    def test_unguarded_route_needs_nothing(self):
        self.assertEqual(self.call("/health")[:2], (200, "ok"))

    def test_guards_pass_and_handler_reads_context(self):
        self.assertEqual(self.call("/expenses/EXP-7", **OK)[:2], (200, "acme|payroll-sync|EXP-7"))

    def test_context_default_then_replaced(self):
        # svc stores caller "anonymous", then replaces it when x-caller is set.
        self.assertEqual(self.call("/expenses/EXP-7", **{"x-api-key": KEY, "x-tenant": "initech"})[:2],
                         (200, "initech|anonymous|EXP-7"))
        self.assertEqual(self.call("/whoami", **{"x-api-key": KEY, "x-caller": "ap-bot", "x-caller-id": "4471"})[:2],
                         (200, "ap-bot#4471"))

    def test_ctx_local_survives_typed_str_helper_and_overwrite(self):
        status, body, _ = self.call("/ctx-helper", **{"x-api-key": KEY, "x-caller": "alice-42"})
        self.assertEqual((status, body), (200, "alice-42|8|1"))

    def test_guard_with_argument_allows_listed_role(self):
        status, body, _ = self.call("/expenses/EXP-7/approve", "POST", **OK, **{"x-roles": "clerk,approver"})
        self.assertEqual((status, body), (200, "approved EXP-7 by payroll-sync for acme"))

    # --- denied (RFC 9457 application/problem+json) --------------------------

    def test_missing_key_is_401_problem_json(self):
        status, prob, _ = self.problem("/expenses/EXP-7?token=do-not-leak")
        self.assertEqual(status, 401)
        self.assertEqual(prob, {
            "type": "about:blank",
            "title": "Unauthorized",
            "status": 401,
            "detail": "unauthorized",
            "instance": "/expenses/EXP-7",
        })

    def test_wrong_key_is_401(self):
        status, prob, _ = self.problem("/expenses/EXP-7", **{**OK, "x-api-key": "k3y"})
        self.assertEqual((status, prob["title"], prob["detail"]), (401, "Unauthorized", "unauthorized"))

    def test_duplicate_auth_header_is_denied(self):
        raw = (
            f"GET /expenses/EXP-7 HTTP/1.1\r\nHost: 127.0.0.1\r\n"
            f"x-api-key: {KEY}\r\nx-api-key: wrong\r\nConnection: close\r\n\r\n"
        ).encode()
        resp = self.srv.raw(raw)
        head, _, body = resp.partition(b"\r\n\r\n")
        self.assertTrue(head.startswith(b"HTTP/1.1 401 "), head)
        prob = json.loads(body)
        self.assertEqual(prob["detail"], "unauthorized")

    def test_guard_without_error_denies_with_default_403(self):
        status, prob, _ = self.problem("/expenses/EXP-7", **{**OK, "x-tenant": "globex"})
        self.assertEqual((status, prob["title"], prob["detail"]), (403, "Forbidden", "forbidden"))
        status, prob, _ = self.problem("/expenses/EXP-7", **{"x-api-key": KEY})
        self.assertEqual((status, prob["title"], prob["detail"]), (403, "Forbidden", "forbidden"))

    def test_error_from_an_allowing_guard_does_not_leak(self):
        # svc tolerates a malformed caller id (error 400 set, guard allows);
        # tenant then denies without an error: 403, not 400.
        status, prob, _ = self.problem("/expenses/EXP-7", **{**OK, "x-tenant": "globex", "x-caller-id": "abc"})
        self.assertEqual((status, prob["status"], prob["detail"]), (403, 403, "forbidden"))

    def test_role_guard_denies_missing_and_lookalike_roles(self):
        for roles in ("", "clerk", "approvers", "pre-approver"):
            status, prob, _ = self.problem("/expenses/EXP-7/approve", "POST", **OK, **{"x-roles": roles})
            self.assertEqual((status, prob["detail"]), (403, "forbidden"), roles)
            self.assertNotIn("requires role", prob["detail"])

    def test_first_denial_wins(self):
        # No key and no role: svc (first) answers; the role guard never runs.
        status, prob, _ = self.problem("/expenses/EXP-7/approve", "POST", **{"x-tenant": "acme"})
        self.assertEqual((status, prob["detail"]), (401, "unauthorized"))
        # Key but unknown tenant: tenant (second) answers before role (third).
        status, prob, _ = self.problem("/expenses/EXP-7/approve", "POST", **{**OK, "x-tenant": "globex"})
        self.assertEqual((status, prob["detail"]), (403, "forbidden"))

    def test_guarded_handler_called_directly_is_still_guarded(self):
        status, prob, _ = self.problem("/summary/EXP-9")
        self.assertEqual((status, prob["detail"]), (401, "unauthorized"))
        self.assertEqual(self.call("/summary/EXP-9", **OK)[:2], (200, "acme|payroll-sync|EXP-9"))

    def test_unknown_route_is_404(self):
        self.assertEqual(self.call("/expenses", **OK)[0], 404)

    # --- custom deny handlers (M "deny" and http set_guard_deny) -------------

    def test_per_handler_custom_deny_metadata(self):
        status, prob, hdrs = self.problem("/custom/EXP-8")
        self.assertEqual(status, 401)
        self.assertEqual(hdrs.get("WWW-Authenticate"), 'Bearer realm="expenses"')
        self.assertEqual(prob, {
            "type": "https://api.example/problems/auth",
            "status": 401,
            "detail": "missing API key",
            "peer_ip": "127.0.0.1",
        })
        self.assertEqual(self.call("/custom/EXP-8", **OK)[:2], (200, "payroll-sync|EXP-8"))

    def test_global_deny_hook_and_fallback_to_builtin(self):
        srv = Server({"API_KEY": KEY, "TENANTS": "acme", "GLOBAL_DENY": "1"}, bin_path=BIN, port_var="APP_PORT")
        try:
            # 401 intercepted by global_deny hook
            status, hdrs, body = srv.get("/expenses/EXP-1", "GET", b"", {})
            self.assertEqual(status, 401)
            self.assertEqual(hdrs.get("Content-Type"), "application/problem+json")
            self.assertEqual(hdrs.get("WWW-Authenticate"), "ApiKey")
            self.assertEqual(json.loads(body), {
                "type": "https://api.example/problems/api-key",
                "status": 401,
                "detail": "missing API key",
            })
            # 403 delegates back to guard_deny -> built-in RFC 9457 problem+json without recursing
            status, hdrs, body = srv.get("/expenses/EXP-1", "GET", b"", {**OK, "x-tenant": "globex"})
            self.assertEqual(status, 403)
            self.assertEqual(hdrs.get("Content-Type"), "application/problem+json")
            self.assertEqual(json.loads(body), {
                "type": "about:blank",
                "title": "Forbidden",
                "status": 403,
                "detail": "forbidden",
                "instance": "/expenses/EXP-1",
            })
            # Per-handler M "deny" still wins over global set_guard_deny
            status, hdrs, body = srv.get("/custom/EXP-1", "GET", b"", {})
            self.assertEqual(status, 401)
            self.assertEqual(hdrs.get("WWW-Authenticate"), 'Bearer realm="expenses"')
        finally:
            srv.stop()

    # --- read-only connection metadata (conn.*) ------------------------------

    def test_connection_metadata_ctx_is_lazy_and_read_only(self):
        status, body, _ = self.call("/conn-info")
        self.assertEqual(status, 200)
        peer_ip, peer_port, local_port, protocol, scheme, tls, spoof, bogus = body.split("|")
        self.assertEqual(peer_ip, "127.0.0.1")
        self.assertGreater(int(peer_port), 0)
        self.assertEqual(int(local_port), self.srv.port)
        self.assertEqual(protocol, "HTTP/1.1")
        self.assertEqual(scheme, "http")
        self.assertEqual(tls, "0")
        self.assertEqual(spoof, "0")
        self.assertEqual(bogus, "0")

    def test_connection_metadata_reports_http_1_0(self):
        raw = self.srv.raw(b"GET /conn-info HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n")
        head, body = raw.split(b"\r\n\r\n", 1)
        self.assertTrue(head.startswith(b"HTTP/1.1 200 "), head)
        parts = body.decode().split("|")
        self.assertEqual(parts[0], "127.0.0.1")
        self.assertEqual(parts[3], "HTTP/1.0")

    # --- isolation -----------------------------------------------------------

    def test_context_is_per_request_under_concurrency(self):
        def one(i):
            caller = f"svc-{i}"
            tenant = "acme" if i % 2 else "initech"
            status, body, _ = self.call(f"/expenses/EXP-{i}", **{"x-api-key": KEY, "x-tenant": tenant, "x-caller": caller})
            return status, body, f"{tenant}|{caller}|EXP-{i}"

        with concurrent.futures.ThreadPoolExecutor(16) as pool:
            for status, body, want in pool.map(one, range(64)):
                self.assertEqual((status, body), (200, want))

    def test_denials_and_successes_interleave(self):
        def one(i):
            if i % 3 == 0:
                status, prob, _ = self.problem("/expenses/EXP-1")
                return status == 401 and prob["detail"] == "unauthorized"
            return self.call("/expenses/EXP-1", **OK)[:2] == (200, "acme|payroll-sync|EXP-1")

        with concurrent.futures.ThreadPoolExecutor(12) as pool:
            self.assertTrue(all(pool.map(one, range(60))))


if __name__ == "__main__":
    unittest.main()
