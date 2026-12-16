#!/usr/bin/env python3
"""spool + multipart integration tests (vendor onboarding uploads).

Drives tests/integration/multipart/vendor_onboarding.llm (VENDOR_APP_BIN).
"""
import base64
import json
import os
import socket
import stat
import sys
import tempfile
import threading
import time
import unittest

sys.path.insert(0, os.path.dirname(__file__))
from test_http_server import Server, status_of  # noqa: E402

BIN = os.environ.get("VENDOR_APP_BIN", "target/vendor_onboarding")


def form(parts, boundary="----llmFormBoundary7MA4YWxkTrZu0gW"):
    out = b""
    for p in parts:
        out += f"--{boundary}\r\n".encode()
        disp = f'Content-Disposition: form-data; name="{p["name"]}"'
        if "filename" in p:
            disp += f'; filename="{p["filename"]}"'
        out += disp.encode() + b"\r\n"
        if "type" in p:
            out += f'Content-Type: {p["type"]}\r\n'.encode()
        out += b"\r\n" + p["data"] + b"\r\n"
    out += f"--{boundary}--\r\n".encode()
    return out, f"multipart/form-data; boundary={boundary}"


def pdf_bytes(n, seed=7):
    head = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n"
    body = bytes((i * seed + (i >> 8)) % 256 for i in range(n - len(head)))
    return head + body


class MultipartTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.spool_dir = tempfile.mkdtemp(prefix="llm-spool-test-")
        os.chmod(cls.spool_dir, 0o700)
        cls.srv = Server({"APP_PORT": "0", "LLM_SPOOL_DIR": cls.spool_dir, "LLM_HTTP_MAX_BODY": str(10 * 1024 * 1024),
                          "LLM_MULTIPART_MAX_PARTS": "6"}, bin_path=BIN, port_var="APP_PORT")

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()

    def upload(self, parts, vendor="V-2201", **kw):
        body, ctype = form(parts, **kw)
        return self.srv.get(f"/vendors/{vendor}/documents", "POST", body, {"Content-Type": ctype})

    def assert_spool_empty(self):
        time.sleep(0.1)
        left = [f for f in os.listdir(self.spool_dir) if f.startswith("up-")]
        self.assertEqual(left, [], "spool files leaked")

    # ---------------------------------------------------------------- positive

    def test_onboarding_with_w9_and_insurance(self):
        w9 = pdf_bytes(48_000)
        coi = pdf_bytes(1_500_000, seed=13)  # crosses many 64 KiB read boundaries
        status, _, body = self.upload([
            {"name": "vendor_name", "data": b"Globex Industrial Supply"},
            {"name": "tax_id", "data": b"12-3456789"},
            {"name": "w9", "filename": "W9 2026 signed.pdf", "type": "application/pdf", "data": w9},
            {"name": "insurance", "filename": "C:\\Users\\ap\\Desktop\\COI.pdf", "type": "application/pdf", "data": coi},
        ])
        self.assertEqual(status, 201, body)
        doc = json.loads(body)
        self.assertEqual(doc["vendor"], "V-2201")
        self.assertEqual(doc["name"], "Globex Industrial Supply")
        self.assertEqual(doc["tax_id"], "12-3456789")
        self.assertEqual(doc["parts"], 4)
        self.assertEqual(doc["w9"]["filename"], "W9 2026 signed.pdf")
        self.assertEqual(doc["w9"]["type"], "application/pdf")
        self.assertEqual(base64.b64decode(doc["w9"]["b64"]), w9)
        self.assertEqual(doc["insurance"]["filename"], "COI.pdf", "client path must be stripped")
        self.assertEqual(doc["insurance"]["size"], len(coi))
        self.assertEqual(base64.b64decode(doc["insurance"]["b64"]), coi)
        self.assert_spool_empty()

    def test_file_containing_boundary_lookalikes(self):
        tricky = b"--not-the-boundary\r\n------llmFormBoundary7MA4YWxkTrZu0g\r\n\r\n--" * 500
        status, _, body = self.upload([{"name": "w9", "filename": "w9.pdf", "data": tricky}])
        self.assertEqual(status, 201, body)
        self.assertEqual(base64.b64decode(json.loads(body)["w9"]["b64"]), tricky)

    def test_optional_file_absent(self):
        status, _, body = self.upload([{"name": "w9", "filename": "w9.pdf", "data": b"%PDF-1.4 tiny"}])
        self.assertEqual(status, 201, body)
        self.assertIsNone(json.loads(body)["insurance"])

    def test_chunked_upload(self):
        body, ctype = form([{"name": "vendor_name", "data": b"Initech"},
                            {"name": "w9", "filename": "w9.pdf", "data": pdf_bytes(200_000)}])
        chunks = [body[i:i + 7000] for i in range(0, len(body), 7000)]
        payload = b"".join(b"%x\r\n%s\r\n" % (len(c), c) for c in chunks) + b"0\r\n\r\n"
        out = self.srv.raw(b"POST /vendors/V-9/documents HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n"
                           b"Content-Type: " + ctype.encode() + b"\r\nConnection: close\r\n\r\n" + payload)
        self.assertEqual(status_of(out), 201, out[:300])
        self.assertIn(b'"size":200000', out)

    def test_near_limit_upload_streams(self):
        big = os.urandom(9 * 1024 * 1024)
        status, _, body = self.upload([{"name": "w9", "filename": "scan.tiff", "type": "image/tiff", "data": big}])
        self.assertEqual(status, 201, body)
        doc = json.loads(body)
        self.assertEqual(doc["w9"]["size"], len(big))
        self.assertEqual(doc["w9"]["b64"], "", "files over 2 MB are not echoed")
        self.assert_spool_empty()

    def test_concurrent_uploads_do_not_mix(self):
        results = {}

        def go(i):
            data = bytes([i]) * (150_000 + i)
            results[i] = (self.upload([{"name": "w9", "filename": f"w9-{i}.pdf", "data": data}], vendor=f"V-{i}"), data)

        threads = [threading.Thread(target=go, args=(i,)) for i in range(12)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        for i, ((status, _, body), data) in results.items():
            self.assertEqual(status, 201)
            doc = json.loads(body)
            self.assertEqual(doc["vendor"], f"V-{i}")
            self.assertEqual(base64.b64decode(doc["w9"]["b64"]), data)
        self.assert_spool_empty()

    def test_raw_scan_to_spool(self):
        data = pdf_bytes(700_000)
        status, _, body = self.srv.get("/scans", "PUT", data, {"Content-Type": "application/pdf"})
        self.assertEqual((status, body), (200, str(len(data)).encode()))
        self.assert_spool_empty()

    def test_file_part_taken_once(self):
        body, ctype = form([{"name": "w9", "filename": "w9.pdf", "data": b"%PDF"}])
        status, _, resp = self.srv.get("/double-take", "POST", body, {"Content-Type": ctype})
        self.assertEqual((status, resp), (200, b"first=1 second=0"))

    # ---------------------------------------------------------------- negative

    def test_missing_required_w9(self):
        status, _, body = self.upload([{"name": "vendor_name", "data": b"Globex"}])
        self.assertEqual((status, body), (422, b"w9 is required"))

    def test_not_multipart(self):
        status, _, body = self.srv.get("/vendors/V-1/documents", "POST", b'{"w9":"..."}', {"Content-Type": "application/json"})
        self.assertEqual(status, 415)
        self.assertIn(b"multipart/form-data", body)

    def test_missing_boundary(self):
        status, _, _ = self.srv.get("/vendors/V-1/documents", "POST", b"x", {"Content-Type": "multipart/form-data"})
        self.assertEqual(status, 400)

    def test_truncated_body(self):
        body, ctype = form([{"name": "w9", "filename": "w9.pdf", "data": pdf_bytes(30_000)}])
        status, _, resp = self.srv.get("/vendors/V-1/documents", "POST", body[:-40], {"Content-Type": ctype})
        self.assertEqual(status, 400)
        self.assertIn(b"truncated", resp)
        self.assert_spool_empty()

    def test_too_many_parts(self):
        parts = [{"name": f"note{i}", "data": b"x"} for i in range(7)]
        status, _, body = self.upload(parts)
        self.assertEqual(status, 413)
        self.assertIn(b"more than 6 parts", body)

    def test_oversized_text_field(self):
        status, _, body = self.upload([{"name": "vendor_name", "data": b"A" * 70_000}])
        self.assertEqual(status, 413)
        self.assertIn(b"vendor_name", body)

    def test_upload_over_body_limit(self):
        big = b"\0" * (10 * 1024 * 1024 + 1)
        body, ctype = form([{"name": "w9", "filename": "huge.pdf", "data": big}])
        out = self.srv.raw(b"POST /vendors/V-1/documents HTTP/1.1\r\nHost: x\r\nContent-Type: " + ctype.encode()
                           + b"\r\nContent-Length: %d\r\n\r\n" % len(body) + body[:100000])
        self.assertEqual(status_of(out), 413)
        self.assert_spool_empty()

    def test_chunked_upload_over_body_limit(self):
        """No Content-Length up front: the limit trips mid-stream, the
        partially written spool file must still be removed."""
        body, ctype = form([{"name": "w9", "filename": "huge.pdf", "data": b"\1" * (11 * 1024 * 1024)}])
        chunks = [body[i:i + 65536] for i in range(0, len(body), 65536)]
        payload = b"".join(b"%x\r\n%s\r\n" % (len(c), c) for c in chunks) + b"0\r\n\r\n"
        out = self.srv.raw(b"POST /vendors/V-1/documents HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n"
                           b"Content-Type: " + ctype.encode() + b"\r\n\r\n" + payload)
        self.assertEqual(status_of(out), 413)
        self.assertIn(b"maximum request size", out)
        self.assert_spool_empty()

    def test_part_without_name(self):
        raw = (b"--B\r\nContent-Disposition: form-data; filename=\"x.pdf\"\r\n\r\ndata\r\n--B--\r\n")
        status, _, body = self.srv.get("/vendors/V-1/documents", "POST", raw, {"Content-Type": "multipart/form-data; boundary=B"})
        self.assertEqual(status, 400)
        self.assertIn(b"without a name", body)
        self.assert_spool_empty()


class SpoolDirectoryTests(unittest.TestCase):
    def test_insecure_spool_dir_refused(self):
        d = tempfile.mkdtemp(prefix="llm-spool-open-")
        os.chmod(d, 0o777)
        srv = Server({"APP_PORT": "0", "LLM_SPOOL_DIR": d}, bin_path=BIN, port_var="APP_PORT")
        try:
            status, _, body = srv.get("/scans", "PUT", b"%PDF", {"Content-Type": "application/pdf"})
            self.assertEqual(status, 500)
            self.assertIn(b"mode 0700", body)
            self.assertEqual(os.listdir(d), [])
        finally:
            srv.stop()

    def test_stale_files_swept_and_others_kept(self):
        d = tempfile.mkdtemp(prefix="llm-spool-sweep-")
        os.chmod(d, 0o700)
        stale = os.path.join(d, "up-" + "ab" * 16)
        fresh = os.path.join(d, "up-" + "cd" * 16)
        foreign = os.path.join(d, "keep-me.txt")
        for p in (stale, fresh, foreign):
            with open(p, "wb") as f:
                f.write(b"x")
        old = time.time() - 7200
        os.utime(stale, (old, old))
        os.utime(foreign, (old, old))
        srv = Server({"APP_PORT": "0", "LLM_SPOOL_DIR": d}, bin_path=BIN, port_var="APP_PORT")
        try:
            status, _, _ = srv.get("/scans", "PUT", b"%PDF-1.4", {"Content-Type": "application/pdf"})
            self.assertEqual(status, 200)
            self.assertFalse(os.path.exists(stale), "stale spool file not swept")
            self.assertTrue(os.path.exists(fresh), "fresh spool file of another process removed")
            self.assertTrue(os.path.exists(foreign), "non-spool file removed")
        finally:
            srv.stop()

    def test_spool_files_are_private(self):
        d = tempfile.mkdtemp(prefix="llm-spool-perm-")
        os.chmod(d, 0o700)
        srv = Server({"APP_PORT": "0", "LLM_SPOOL_DIR": d, "LLM_HTTP_BODY_TIMEOUT_MS": "3000"},
                     bin_path=BIN, port_var="APP_PORT")
        try:
            # Hold an upload open mid-body so the spool file exists, then inspect it.
            s = socket.create_connection(("127.0.0.1", srv.port))
            s.sendall(b"PUT /scans HTTP/1.1\r\nHost: x\r\nContent-Length: 100000\r\n\r\n" + b"x" * 5000)
            mode = None
            for _ in range(40):
                files = [f for f in os.listdir(d) if f.startswith("up-")]
                if files:
                    mode = stat.S_IMODE(os.stat(os.path.join(d, files[0])).st_mode)
                    break
                time.sleep(0.05)
            s.close()
            self.assertEqual(mode, 0o600)
        finally:
            srv.stop()


if __name__ == "__main__":
    unittest.main(verbosity=2)
