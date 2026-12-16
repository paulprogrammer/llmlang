"""Route guards and request context (SPEC-guards.md) on a real server.

The server is tests/integration/guards/expense_api.llm: an internal expense
approval API behind an API-key guard, a tenant guard and a role guard.
"""
import concurrent.futures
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

    def test_guard_with_argument_allows_listed_role(self):
        status, body, _ = self.call("/expenses/EXP-7/approve", "POST", **OK, **{"x-roles": "clerk,approver"})
        self.assertEqual((status, body), (200, "approved EXP-7 by payroll-sync for acme"))

    # --- denied --------------------------------------------------------------

    def test_missing_key_is_401_with_the_guards_message(self):
        status, body, hdrs = self.call("/expenses/EXP-7")
        self.assertEqual((status, body), (401, "missing API key"))
        self.assertEqual(hdrs.get("Content-Type"), "text/plain")

    def test_wrong_key_is_401(self):
        self.assertEqual(self.call("/expenses/EXP-7", **{**OK, "x-api-key": "k3y"})[:2], (401, "invalid API key"))

    def test_guard_without_error_denies_with_default_403(self):
        self.assertEqual(self.call("/expenses/EXP-7", **{**OK, "x-tenant": "globex"})[:2], (403, "forbidden"))
        self.assertEqual(self.call("/expenses/EXP-7", **{"x-api-key": KEY})[:2], (403, "forbidden"))

    def test_error_from_an_allowing_guard_does_not_leak(self):
        # svc tolerates a malformed caller id (error 400 set, guard allows);
        # tenant then denies without an error: 403, not 400.
        self.assertEqual(self.call("/expenses/EXP-7", **{**OK, "x-tenant": "globex", "x-caller-id": "abc"})[:2],
                         (403, "forbidden"))

    def test_role_guard_denies_missing_and_lookalike_roles(self):
        for roles in ("", "clerk", "approvers", "pre-approver"):
            status, body, _ = self.call("/expenses/EXP-7/approve", "POST", **OK, **{"x-roles": roles})
            self.assertEqual((status, body), (403, "requires role approver"), roles)

    def test_first_denial_wins(self):
        # No key and no role: svc (first) answers; the role guard never runs.
        status, body, _ = self.call("/expenses/EXP-7/approve", "POST", **{"x-tenant": "acme"})
        self.assertEqual((status, body), (401, "missing API key"))
        # Key but unknown tenant: tenant (second) answers before role (third).
        status, body, _ = self.call("/expenses/EXP-7/approve", "POST", **{**OK, "x-tenant": "globex"})
        self.assertEqual((status, body), (403, "forbidden"))

    def test_guarded_handler_called_directly_is_still_guarded(self):
        self.assertEqual(self.call("/summary/EXP-9")[:2], (401, "missing API key"))
        self.assertEqual(self.call("/summary/EXP-9", **OK)[:2], (200, "acme|payroll-sync|EXP-9"))

    def test_unknown_route_is_404(self):
        self.assertEqual(self.call("/expenses", **OK)[0], 404)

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
                return self.call("/expenses/EXP-1")[:2] == (401, "missing API key")
            return self.call("/expenses/EXP-1", **OK)[:2] == (200, "acme|payroll-sync|EXP-1")

        with concurrent.futures.ThreadPoolExecutor(12) as pool:
            self.assertTrue(all(pool.map(one, range(60))))


if __name__ == "__main__":
    unittest.main()
