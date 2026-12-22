#!/usr/bin/env python3
"""End-to-end accounts-payable intake: jose + multipart + spool + store_gcs + pg.

Drives tests/integration/e2e/payables.llm (PAYABLES_BIN) against a real
PostgreSQL 17 (TLS, verify-full), a mock Google Cloud Storage and a mock
IAP key endpoint. Each test checks the HTTP answer and the state left in
both the database and the bucket.
"""
import concurrent.futures
import hashlib
import os
import sys
import tempfile
import time
import unittest
import urllib.parse

sys.path.insert(0, os.path.dirname(__file__))
import test_pg  # noqa: E402
from jose_keys import Key, make_jwt  # noqa: E402
from mock_gcs import MockGCS  # noqa: E402
from test_http_server import Server  # noqa: E402
from test_jose import AUD, IdP, iap_claims  # noqa: E402

BIN = os.environ.get("PAYABLES_BIN", "target/payables")
BUCKET = "acme-ap-documents"
CLERK = "sam.clerk@acme.example"
CONTROLLER = "dana.controller@acme.example"

SCHEMA = """
CREATE TABLE submissions (
    number text PRIMARY KEY,
    vendor_id int NOT NULL REFERENCES vendors(id),
    amount_cents bigint NOT NULL CHECK (amount_cents > 0),
    pdf_key text NOT NULL,
    submitted_by text NOT NULL,
    approved boolean NOT NULL DEFAULT false,
    approved_by text,
    CONSTRAINT segregation_of_duties CHECK (approved_by IS NULL OR approved_by <> submitted_by));
CREATE TABLE submission_audit (
    id bigserial PRIMARY KEY,
    number text NOT NULL REFERENCES submissions(number),
    actor text NOT NULL,
    action text NOT NULL,
    at timestamptz NOT NULL DEFAULT now());
"""


def pdf(n, seed=5):
    return b"%PDF-1.7\n" + bytes((i * seed + (i >> 7)) % 256 for i in range(n)) + b"\n%%EOF\n"


def form(number, cents="412500", vendor="42", document=None, filename="invoice.pdf"):
    b = "----apIntake7MA4YWxkTrZu0gW"
    parts = []
    for name, value in (("invoice_number", number), ("amount_cents", cents), ("vendor_id", vendor)):
        if value is not None:
            parts.append(f"--{b}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n".encode())
    if document is not None:
        parts.append(f"--{b}\r\nContent-Disposition: form-data; name=\"pdf\"; filename=\"{filename}\"\r\n"
                     "Content-Type: application/pdf\r\n\r\n".encode() + document + b"\r\n")
    return b"".join(parts) + f"--{b}--\r\n".encode(), {"Content-Type": f"multipart/form-data; boundary={b}"}


PG = None


def setUpModule():
    global PG
    if not test_pg.container_available():
        raise unittest.SkipTest(test_pg.unavailable_reason())
    PG = test_pg.Postgres()
    PG.psql(SCHEMA)


def tearDownModule():
    if PG:
        PG.stop()


class PayablesTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.idp = IdP()
        cls.sa = Key("RSA", "ap-uploader-1")
        cls.gcs = MockGCS(sa_key=cls.sa)
        creds = os.path.join(tempfile.mkdtemp(prefix="ap-creds-"), "sa.json")
        cls.gcs.write_key_file(creds, cls.sa)
        spool = tempfile.mkdtemp(prefix="ap-spool-")
        os.chmod(spool, 0o700)
        cls.spool = spool
        cls.env = {
            "APP_PORT": "0",
            "PG_URL": PG.url(), "PG_POOL_SIZE": "4",
            "STORE_URL": f"gs://{BUCKET}/ap?credentials={creds}", "STORE_GCS_ENDPOINT": cls.gcs.base,
            "STORE_GCS_RETRY_BASE_MS": "10",
            "JOSE_IAP_JWKS_URL": cls.idp.base + "/iap/jwk", "JOSE_ALLOW_INSECURE_HTTP": "1", "IAP_AUDIENCE": AUD,
            "LLM_FETCH_ALLOW_PRIVATE_NET": "1",
            "LLM_SPOOL_DIR": spool, "LLM_HTTP_MAX_BODY": str(4 * 1024 * 1024),
        }
        cls.srv = Server(cls.env, bin_path=BIN, port_var="APP_PORT")

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()
        cls.gcs.stop()
        cls.idp.stop()

    def setUp(self):
        PG.psql("TRUNCATE submission_audit, submissions, audit, invoices, budgets, vendors RESTART IDENTITY CASCADE;"
                "INSERT INTO vendors VALUES (42, 'Acme Industrial Supply'), (77, 'Globex Freight');"
                "INSERT INTO budgets VALUES (42, 1000000);")
        self.gcs.objects.clear()
        self.gcs.fail_next = 0

    # --- helpers -----------------------------------------------------------
    def token(self, email, **over):
        return make_jwt(self.idp.iap_keys[0], iap_claims(email=email, **over))

    def call(self, path, method="GET", body=b"", headers=None, who=CLERK, token=None):
        h = dict(headers or {})
        if token is not None or who is not None:
            h["x-goog-iap-jwt-assertion"] = token if token is not None else self.token(who)
        return self.srv.get(path, method, body, h)

    def submit(self, number, document, who=CLERK, **kw):
        body, headers = form(number, document=document, **kw)
        return self.call("/payables/invoices", "POST", body, headers, who=who)

    def stored(self, number):
        return self.gcs.objects.get((BUCKET, f"ap/invoices/{number}.pdf"), (None,))[0]

    def row(self, number):
        return PG.psql(f"SELECT approved, coalesce(approved_by, '-'), submitted_by FROM submissions "
                       f"WHERE number = '{number}'")

    # --- the business flow ---------------------------------------------------
    def test_submit_approve_download_and_share(self):
        doc = pdf(300_000)
        status, _, body = self.submit("INV-2026-0042", doc)
        self.assertEqual((status, body), (201, b"invoices/INV-2026-0042.pdf"))
        self.assertEqual(self.stored("INV-2026-0042"), doc)
        self.assertEqual(self.row("INV-2026-0042"), f"f|-|{CLERK}")

        status, _, body = self.call("/payables/invoices/INV-2026-0042/approve", "POST", who=CONTROLLER)
        self.assertEqual((status, body), (200, b"approved"))
        self.assertEqual(self.row("INV-2026-0042"), f"t|{CONTROLLER}|{CLERK}")
        self.assertEqual(PG.psql("SELECT remaining_cents FROM budgets WHERE vendor_id = 42"), "587500")
        self.assertEqual(PG.psql("SELECT actor FROM submission_audit"), CONTROLLER)

        status, headers, body = self.call("/payables/invoices/INV-2026-0042/pdf", who=CONTROLLER)
        self.assertEqual(status, 200)
        self.assertEqual(headers["Content-Type"], "application/pdf")
        self.assertEqual(hashlib.sha256(body).hexdigest(), hashlib.sha256(doc).hexdigest())

        status, _, body = self.call("/payables/invoices/INV-2026-0042/link", who=CONTROLLER)
        self.assertEqual(status, 200, body)
        url = urllib.parse.urlsplit(body.decode())
        self.assertEqual(url.path, f"/{BUCKET}/ap/invoices/INV-2026-0042.pdf")
        self.assertEqual(dict(urllib.parse.parse_qsl(url.query))["X-Goog-Expires"], "900")

    def test_clerks_submit_concurrently(self):
        docs = {f"INV-2026-1{i:03d}": pdf(40_000 + i, seed=i + 2) for i in range(12)}
        clerks = [f"clerk{i % 3}@acme.example" for i in range(12)]
        with concurrent.futures.ThreadPoolExecutor(12) as ex:
            results = list(ex.map(lambda a: self.submit(a[0], a[1], who=a[2])[0],
                                  [(n, d, c) for (n, d), c in zip(docs.items(), clerks)]))
        self.assertEqual(results, [201] * 12)
        self.assertEqual(PG.psql("SELECT count(*) FROM submissions"), "12")
        for number, doc in docs.items():
            self.assertEqual(self.stored(number), doc, number)

    # --- authentication --------------------------------------------------------
    def test_requests_without_iap_are_rejected_and_leave_no_trace(self):
        body, headers = form("INV-2026-2001", document=pdf(1000))
        status, _, _ = self.call("/payables/invoices", "POST", body, headers, who=None)
        self.assertEqual(status, 401)
        self.assertEqual(PG.psql("SELECT count(*) FROM submissions"), "0")
        self.assertEqual(self.gcs.objects, {})

    def test_forged_and_expired_assertions_rejected(self):
        forged = make_jwt(Key("EC", "iap-1"), iap_claims(email=CONTROLLER))
        self.assertEqual(self.call("/payables/invoices/X/pdf", token=forged)[0], 401)
        expired = self.token(CONTROLLER, iat=int(time.time()) - 7200, exp=int(time.time()) - 3600)
        self.assertEqual(self.call("/payables/invoices/X/pdf", token=expired)[0], 401)
        wrong_aud = self.token(CONTROLLER, aud="/projects/1/global/backendServices/other")
        self.assertEqual(self.call("/payables/invoices/X/pdf", token=wrong_aud)[0], 401)

    # --- business rules -------------------------------------------------------
    def test_submitter_cannot_approve_own_invoice(self):
        self.submit("INV-2026-3001", pdf(2000))
        status, _, body = self.call("/payables/invoices/INV-2026-3001/approve", "POST", who=CLERK)
        self.assertEqual(status, 409)
        self.assertIn(b"segregation_of_duties", body)
        self.assertEqual(self.row("INV-2026-3001"), f"f|-|{CLERK}")
        self.assertEqual(PG.psql("SELECT remaining_cents FROM budgets WHERE vendor_id = 42"), "1000000")
        self.assertEqual(PG.psql("SELECT count(*) FROM submission_audit"), "0")

    def test_duplicate_invoice_number_keeps_original_document(self):
        original = pdf(5000, seed=3)
        self.assertEqual(self.submit("INV-2026-3002", original)[0], 201)
        status, _, body = self.submit("INV-2026-3002", pdf(5000, seed=9), who="eve.clerk@acme.example")
        self.assertEqual(status, 409)
        self.assertIn(b"23505", body)
        self.assertEqual(self.stored("INV-2026-3002"), original, "duplicate overwrote the original PDF")
        self.assertEqual(self.row("INV-2026-3002"), f"f|-|{CLERK}")

    def test_over_budget_approval_rolls_back(self):
        self.submit("INV-2026-3003", pdf(2000), cents="1500000")
        status, _, body = self.call("/payables/invoices/INV-2026-3003/approve", "POST", who=CONTROLLER)
        self.assertEqual(status, 409)
        self.assertIn(b"23514", body)
        self.assertEqual(self.row("INV-2026-3003"), f"f|-|{CLERK}")

    # --- failure handling across components ----------------------------------
    def test_storage_outage_leaves_no_ledger_row(self):
        self.gcs.fail_next = 50
        status, _, body = self.submit("INV-2026-4001", pdf(3000))
        self.gcs.fail_next = 0
        self.assertEqual(status, 503)
        self.assertIn(b"GCS unavailable", body)
        self.assertEqual(PG.psql("SELECT count(*) FROM submissions"), "0")
        self.assertEqual(self.submit("INV-2026-4001", pdf(3000))[0], 201, "retry after recovery")

    def test_path_traversal_in_invoice_number(self):
        status, _, body = self.submit("../../payroll/2026", pdf(1000))
        self.assertEqual(status, 400)
        self.assertEqual(PG.psql("SELECT count(*) FROM submissions"), "0")
        self.assertEqual(self.gcs.objects, {})

    def test_malformed_forms(self):
        self.assertEqual(self.submit("INV-2026-5001", None)[0], 400)
        status, _, body = self.submit("INV-2026-5002", pdf(100), cents="4,125.00")
        self.assertEqual(status, 400)
        self.assertIn(b"not a decimal integer", body)
        status, _, body = self.submit("INV-2026-5003", pdf(100), vendor="999")
        self.assertEqual(status, 409)
        self.assertIn(b"23503", body)
        self.assertEqual(PG.psql("SELECT count(*) FROM submissions"), "0")
        self.assertEqual(self.gcs.objects, {})

    def test_oversized_upload_rejected_before_any_work(self):
        body, headers = form("INV-2026-6001", document=pdf(5 * 1024 * 1024))
        headers["x-goog-iap-jwt-assertion"] = self.token(CLERK)
        head = (f"POST /payables/invoices HTTP/1.1\r\nHost: 127.0.0.1\r\n"
                f"Content-Length: {len(body)}\r\n"
                + "".join(f"{k}: {v}\r\n" for k, v in headers.items())
                + "\r\n").encode()
        out = self.srv.raw(head + body[:65536])
        self.assertTrue(out.startswith(b"HTTP/1.1 413 "), out[:200])
        self.assertEqual(PG.psql("SELECT count(*) FROM submissions"), "0")
        self.assertEqual(self.gcs.objects, {})
        leftovers = [f for f in os.listdir(self.spool) if f.startswith("up-")]
        self.assertEqual(leftovers, [], "spool files leaked")

    def test_unknown_invoice(self):
        self.assertEqual(self.call("/payables/invoices/INV-NOPE/pdf", who=CONTROLLER)[0], 404)
        self.assertEqual(self.call("/payables/invoices/INV-NOPE/approve", "POST", who=CONTROLLER)[0], 409)


if __name__ == "__main__":
    unittest.main(verbosity=2)
