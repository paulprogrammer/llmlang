#!/usr/bin/env python3
"""store (file backend) and store_gcs integration tests.

Drives tests/integration/store/invoice_archive.llm (INVOICE_APP_BIN). The
same contract runs against file:// and gs:// (mock GCS); backend-specific
classes cover atomicity and containment (file) and auth, retries,
resumable uploads, integrity and signed URLs (GCS).
"""
import base64
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.parse

sys.path.insert(0, os.path.dirname(__file__))
from jose_keys import Key  # noqa: E402
from mock_gcs import MockGCS, crc_b64  # noqa: E402
from test_http_server import Server  # noqa: E402

BIN = os.environ.get("INVOICE_APP_BIN", "target/invoice_archive")


def invoice_pdf(n, seed=3):
    return b"%PDF-1.7\n" + bytes((i * seed + (i >> 9)) % 256 for i in range(n - 9))


class StoreContract:
    """Behavior every backend must provide. Subclasses set up self.srv."""

    def put(self, inv, data):
        return self.srv.get(f"/invoices/{inv}", "PUT", data, {"Content-Type": "application/pdf"})

    def test_put_get_roundtrip(self):
        pdf = invoice_pdf(250_000)
        self.assertEqual(self.put("INV-4417", pdf)[0], 201)
        status, headers, body = self.srv.get("/invoices/INV-4417")
        self.assertEqual(status, 200)
        self.assertEqual(body, pdf)
        self.assertEqual(headers["Content-Type"], "application/pdf")

    def test_overwrite_replaces_content(self):
        self.put("INV-5000", b"%PDF draft")
        self.put("INV-5000", b"%PDF final, approved by AP")
        self.assertEqual(self.srv.get("/invoices/INV-5000")[2], b"%PDF final, approved by AP")

    def test_metadata_reports_size_type_and_crc32c(self):
        pdf = invoice_pdf(31_337)
        self.put("INV-6001", pdf)
        status, _, body = self.srv.get("/invoices/INV-6001/meta")
        self.assertEqual(status, 200, body)
        meta = json.loads(body)
        self.assertEqual(meta["key"], "invoices/INV-6001.pdf")
        self.assertEqual(meta["size"], len(pdf))
        self.assertEqual(meta["content_type"], "application/pdf")
        self.assertEqual(meta["crc32c"], crc_b64(pdf))

    def test_range_read(self):
        pdf = invoice_pdf(10_000)
        self.put("INV-7000", pdf)
        status, _, body = self.srv.get("/invoices/INV-7000/range/4096/100")
        self.assertEqual(status, 206)
        self.assertEqual(body, pdf[4096:4196])

    def test_multipart_upload_to_store(self):
        pdf = invoice_pdf(120_000)
        b = "----acmeBoundary"
        form = (f"--{b}\r\nContent-Disposition: form-data; name=\"pdf\"; filename=\"INV-8000.pdf\"\r\n"
                "Content-Type: application/pdf\r\n\r\n").encode() + pdf + f"\r\n--{b}--\r\n".encode()
        status, _, body = self.srv.get("/invoices/INV-8000/upload", "POST", form,
                                       {"Content-Type": f"multipart/form-data; boundary={b}"})
        self.assertEqual(status, 201, body)
        self.assertEqual(self.srv.get("/invoices/INV-8000")[2], pdf)

    def test_list_with_prefix_and_paging(self):
        for i in range(7):
            self.put(f"LST-{i:02d}", b"%PDF " + str(i).encode())
        seen, token, pages = [], "", 0
        while True:
            status, _, body = self.srv.get("/invoices", headers={"X-Prefix": "invoices/LST-", "X-Page-Token": token})
            self.assertEqual(status, 200, body)
            page = json.loads(body)
            seen += [it["key"] for it in page["items"]]
            pages += 1
            token = page["next_page_token"]
            if not token:
                break
        self.assertEqual(seen, [f"invoices/LST-{i:02d}.pdf" for i in range(7)])
        self.assertEqual(pages, 3, "LLM_STORE_LIST_PAGE=3 should give 3 pages for 7 objects")

    def test_delete(self):
        self.put("INV-9000", b"%PDF void")
        status, _, _ = self.srv.get("/invoices/INV-9000", "DELETE")
        self.assertEqual(status, 204)
        self.assertEqual(self.srv.get("/invoices/INV-9000")[0], 404)
        status, _, body = self.srv.get("/invoices/INV-9000", "DELETE")
        self.assertEqual(status, 404)

    def test_missing_object(self):
        status, _, body = self.srv.get("/invoices/INV-NOPE")
        self.assertEqual(status, 404)
        self.assertIn(b"INV-NOPE", body)
        self.assertEqual(self.srv.get("/invoices/INV-NOPE/meta")[0], 404)

    def test_concurrent_writers(self):
        results = {}

        def go(i):
            data = invoice_pdf(40_000 + i, seed=i + 1)
            results[i] = (self.put(f"CC-{i}", data)[0], data)

        threads = [threading.Thread(target=go, args=(i,)) for i in range(16)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        for i, (status, data) in results.items():
            self.assertEqual(status, 201)
            self.assertEqual(self.srv.get(f"/invoices/CC-{i}")[2], data)

    def test_rejected_keys(self):
        for bad in ["../../etc/passwd", "/abs/path", "a//b", "a/./b", "x/../y", "trailing/", ".llm-meta/x",
                    "a\\b", "x" * 1100]:
            status, _, body = self.srv.get("/raw-key", "PUT", b"probe", {"X-Key": bad})
            self.assertEqual(status, 400, f"key {bad!r} accepted: {body!r}")
        self.assertEqual(self.srv.get("/raw-key", "PUT", b"p", {"X-Key": "ok/key with spaces+unicode-é.txt"})[0], 201)


class FileStoreTests(StoreContract, unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = tempfile.mkdtemp(prefix="invoice-archive-")
        spool = tempfile.mkdtemp(prefix="llm-spool-store-")
        os.chmod(spool, 0o700)
        cls.srv = Server({"APP_PORT": "0", "STORE_URL": "file://" + cls.root, "LLM_SPOOL_DIR": spool,
                          "LLM_STORE_LIST_PAGE": "3"}, bin_path=BIN, port_var="APP_PORT")

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()

    def test_atomic_writes_leave_no_temp_files(self):
        self.put("ATM-1", invoice_pdf(500_000))
        self.assertEqual(os.listdir(os.path.join(self.root, ".llm-tmp")), [])
        with open(os.path.join(self.root, "invoices", "ATM-1.pdf"), "rb") as f:
            self.assertEqual(f.read(), invoice_pdf(500_000))

    def test_symlink_escape_refused(self):
        outside = tempfile.mkdtemp(prefix="outside-")
        with open(os.path.join(outside, "secret.pdf"), "wb") as f:
            f.write(b"payroll")
        os.makedirs(os.path.join(self.root, "invoices"), exist_ok=True)
        link = os.path.join(self.root, "invoices", "LEAK.pdf")
        if not os.path.lexists(link):
            os.symlink(os.path.join(outside, "secret.pdf"), link)
        status, _, body = self.srv.get("/invoices/LEAK")
        self.assertIn(status, (403, 404))
        self.assertNotIn(b"payroll", body)
        os.makedirs(os.path.join(self.root, "evil"), exist_ok=True)
        dlink = os.path.join(self.root, "evil", "dir")
        if not os.path.lexists(dlink):
            os.symlink(outside, dlink)
        status, _, _ = self.srv.get("/raw-key", "PUT", b"x", {"X-Key": "evil/dir/planted.txt"})
        self.assertEqual(status, 403)
        self.assertFalse(os.path.exists(os.path.join(outside, "planted.txt")))
        self.assertIn(self.srv.get("/invoices/LEAK", "DELETE")[0], (403, 404))
        self.assertTrue(os.path.exists(os.path.join(outside, "secret.pdf")), "delete followed a symlink")

    def test_signed_url_unsupported(self):
        self.put("SGN-1", b"%PDF")
        status, _, body = self.srv.get("/invoices/SGN-1/link")
        self.assertEqual(status, 501)
        self.assertIn(b"cannot sign", body)

    def test_unknown_scheme_and_missing_dir(self):
        srv = Server({"APP_PORT": "0", "STORE_URL": "s3://acme/x"}, bin_path=BIN, port_var="APP_PORT")
        try:
            status, _, body = srv.get("/invoices/A")
            self.assertEqual(status, 501)
            self.assertIn(b"no backend for scheme 's3'", body)
        finally:
            srv.stop()
        srv = Server({"APP_PORT": "0", "STORE_URL": "file:///nonexistent/archive"}, bin_path=BIN, port_var="APP_PORT")
        try:
            self.assertEqual(srv.get("/invoices/A")[0], 404)
        finally:
            srv.stop()


class GcsStoreTests(StoreContract, unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.sa = Key("RSA", "sa-invoices-1")
        cls.gcs = MockGCS(sa_key=cls.sa)
        cls.keyfile = os.path.join(tempfile.mkdtemp(prefix="gcs-creds-"), "key.json")
        cls.gcs.write_key_file(cls.keyfile, cls.sa)
        spool = tempfile.mkdtemp(prefix="llm-spool-gcs-")
        os.chmod(spool, 0o700)
        cls.env = {"APP_PORT": "0", "STORE_URL": f"gs://acme-invoices/archive/2026?credentials={cls.keyfile}",
                   "STORE_GCS_ENDPOINT": cls.gcs.base, "LLM_SPOOL_DIR": spool, "LLM_STORE_LIST_PAGE": "3",
                   "STORE_GCS_RETRY_BASE_MS": "10", "STORE_GCS_RESUMABLE_THRESHOLD": str(1024 * 1024),
                   "STORE_GCS_CHUNK_BYTES": str(256 * 1024), "LLM_HTTP_MAX_BODY": str(10 * 1024 * 1024)}
        cls.srv = Server(cls.env, bin_path=BIN, port_var="APP_PORT")

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()
        cls.gcs.stop()

    def test_objects_live_under_prefix(self):
        self.put("PFX-1", b"%PDF")
        self.assertIn(("acme-invoices", "archive/2026/invoices/PFX-1.pdf"), self.gcs.objects)

    def test_token_cached_across_requests(self):
        self.put("TOK-0", b"%PDF")
        before = self.gcs.token_grants
        for i in range(10):
            self.assertEqual(self.put(f"TOK-{i}", b"%PDF")[0], 201)
        self.assertEqual(self.gcs.token_grants, before, "a token was fetched per request")

    def test_revoked_token_refreshed_once(self):
        self.put("REV-0", b"%PDF")
        before = self.gcs.token_grants
        self.gcs.revoke = True
        self.assertEqual(self.srv.get("/invoices/REV-0")[0], 200)
        self.assertEqual(self.gcs.token_grants, before + 1)

    def test_transient_503s_are_retried(self):
        self.gcs.fail_next = 2
        self.assertEqual(self.put("RTY-1", b"%PDF retried")[0], 201)
        self.assertEqual(self.srv.get("/invoices/RTY-1")[2], b"%PDF retried")

    def test_persistent_outage_reports_503(self):
        self.gcs.fail_next = 50
        try:
            status, _, body = self.srv.get("/invoices/ANY")
            self.assertEqual(status, 503)
            self.assertIn(b"GCS unavailable", body)
        finally:
            self.gcs.fail_next = 0

    def test_resumable_upload(self):
        pdf = invoice_pdf(3 * 1024 * 1024 + 12345)
        self.assertEqual(self.put("BIG-1", pdf)[0], 201)
        self.assertEqual(self.gcs.objects[("acme-invoices", "archive/2026/invoices/BIG-1.pdf")][0], pdf)
        chunk_puts = [r for r in self.gcs.requests if r[1].startswith("/upload/session/")]
        self.assertGreaterEqual(len(chunk_puts), 13)

    def test_resumable_upload_survives_failed_and_dropped_chunks(self):
        pdf = invoice_pdf(2 * 1024 * 1024, seed=11)
        self.gcs.fail_chunks = 2
        self.gcs.drop_chunks = 1
        status, _, body = self.put("BIG-2", pdf)
        self.assertEqual(status, 201, body)
        self.assertEqual(self.gcs.objects[("acme-invoices", "archive/2026/invoices/BIG-2.pdf")][0], pdf)

    def test_corrupted_upload_detected_and_removed(self):
        self.gcs.corrupt_next = 1
        status, _, body = self.put("BAD-1", b"%PDF will be corrupted in flight")
        self.assertEqual(status, 502)
        self.assertIn(b"integrity check failed", body)
        self.assertNotIn(("acme-invoices", "archive/2026/invoices/BAD-1.pdf"), self.gcs.objects)

    def test_download_size_cap(self):
        self.put("CAP-1", invoice_pdf(400_000))
        srv = Server(dict(self.env, LLM_STORE_MAX_DOWNLOAD="100000"), bin_path=BIN, port_var="APP_PORT")
        try:
            status, _, body = srv.get("/invoices/CAP-1")
            self.assertEqual(status, 413)
        finally:
            srv.stop()

    def test_v4_signed_url_verifies(self):
        self.put("SGN-2", b"%PDF")
        status, _, body = self.srv.get("/invoices/SGN-2/link")
        self.assertEqual(status, 200, body)
        url = body.decode()
        u = urllib.parse.urlsplit(url)
        self.assertEqual(u.path, "/acme-invoices/archive/2026/invoices/SGN-2.pdf")
        q = urllib.parse.parse_qsl(u.query)
        params = dict(q)
        self.assertEqual(params["X-Goog-Algorithm"], "GOOG4-RSA-SHA256")
        self.assertEqual(params["X-Goog-Expires"], "900")
        self.assertTrue(params["X-Goog-Credential"].startswith("invoices@acme-prod.iam.gserviceaccount.com/"))
        signed = [(k, v) for k, v in q if k != "X-Goog-Signature"]
        canon_q = "&".join(f"{urllib.parse.quote(k, safe='-_.~')}={urllib.parse.quote(v, safe='-_.~')}"
                           for k, v in sorted(signed))
        canonical = f"GET\n{u.path}\n{canon_q}\nhost:{u.netloc}\n\nhost\nUNSIGNED-PAYLOAD"
        scope = params["X-Goog-Credential"].split("/", 1)[1]
        to_sign = f"GOOG4-RSA-SHA256\n{params['X-Goog-Date']}\n{scope}\n{hashlib.sha256(canonical.encode()).hexdigest()}"
        self.assertTrue(self.sa.verify(to_sign.encode(), bytes.fromhex(params["X-Goog-Signature"])),
                        "signed URL signature does not verify")


class GcsCredentialTests(unittest.TestCase):
    def test_metadata_server_credentials(self):
        gcs = MockGCS()
        spool = tempfile.mkdtemp(prefix="llm-spool-md-")
        os.chmod(spool, 0o700)
        srv = Server({"APP_PORT": "0", "STORE_URL": "gs://acme-invoices", "STORE_GCS_ENDPOINT": gcs.base,
                      "GCE_METADATA_HOST": f"127.0.0.1:{gcs.port}", "GOOGLE_APPLICATION_CREDENTIALS": "",
                      "LLM_SPOOL_DIR": spool}, bin_path=BIN, port_var="APP_PORT")
        try:
            self.assertEqual(srv.get("/invoices/MD-1", "PUT", b"%PDF", {})[0], 201)
            self.assertEqual(gcs.metadata_grants, 1)
            status, _, body = srv.get("/invoices/MD-1/link")
            self.assertEqual(status, 501, "metadata credentials cannot sign URLs locally")
        finally:
            srv.stop()
            gcs.stop()

    def test_wrong_key_rejected_by_token_endpoint(self):
        real, imposter = Key("RSA", "sa-real"), Key("RSA", "sa-real")
        gcs = MockGCS(sa_key=real)
        keyfile = os.path.join(tempfile.mkdtemp(), "key.json")
        gcs.write_key_file(keyfile, imposter)
        srv = Server({"APP_PORT": "0", "STORE_URL": f"gs://acme-invoices?credentials={keyfile}",
                      "STORE_GCS_ENDPOINT": gcs.base}, bin_path=BIN, port_var="APP_PORT")
        try:
            status, _, body = srv.get("/invoices/X")
            self.assertEqual(status, 403)
            self.assertIn(b"Invalid JWT Signature", body)
        finally:
            srv.stop()
            gcs.stop()

    def test_bad_bucket_and_options(self):
        for url in ["gs://Bad_Bucket", "gs://acme-invoices?region=us"]:
            srv = Server({"APP_PORT": "0", "STORE_URL": url}, bin_path=BIN, port_var="APP_PORT")
            try:
                status, _, body = srv.get("/invoices/X")
                self.assertEqual(status, 400, (url, body))
            finally:
                srv.stop()


if __name__ == "__main__":
    unittest.main(verbosity=2)
