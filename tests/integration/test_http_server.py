#!/usr/bin/env python3
"""core-http-server integration tests.

Drives tests/integration/http/orders_api.llm (compiled by the caller, path in
ORDERS_API_BIN) over real sockets. Standard library only.

Positive: concurrency (slow upstream calls overlap), keep-alive, pipelining,
chunked bodies, Expect: 100-continue, dynamic routes, custom status and
headers, graceful SIGTERM drain.
Negative: oversized bodies, smuggling-style framing, bad Content-Length,
oversized heads, slowloris heads, stalled bodies, unknown transfer codings,
bad Expect, malformed request lines, panicking handlers, handlers that never
respond, header injection, connection cap backpressure.
"""
import http.client
import json
import os
import signal
import socket
import subprocess
import sys
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BIN = os.environ.get("ORDERS_API_BIN", "target/orders_api")


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class SlowInventory(BaseHTTPRequestHandler):
    """Upstream inventory service that takes 1 s per call."""

    def log_message(self, *args):
        pass

    def do_GET(self):
        time.sleep(1.0)
        body = json.dumps({"sku": "WIDGET-9", "on_hand": 42}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Server:
    def __init__(self, extra_env=None, bin_path=None, port_var="ORDERS_PORT"):
        self.port = free_port()
        env = dict(os.environ)
        env.update({
            "LLM_HTTP_MAX_BODY": str(1024 * 1024),
            "LLM_HTTP_HEADER_TIMEOUT_MS": "1000",
            "LLM_HTTP_BODY_TIMEOUT_MS": "1500",
            "LLM_HTTP_IDLE_TIMEOUT_MS": "3000",
            "LLM_CARRIERS": "4",
        })
        env.update(extra_env or {})
        env[port_var] = str(self.port)
        name = os.path.basename(bin_path or BIN)
        self.log = open(f"target/{name}_{self.port}.log", "w+")
        self.proc = subprocess.Popen([bin_path or BIN], env=env, stdout=self.log, stderr=subprocess.STDOUT)
        deadline = time.time() + 10
        while time.time() < deadline:
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.2).close()
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("server did not start")

    def stop(self):
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                self.proc.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self.log.close()

    def output(self):
        self.log.flush()
        self.log.seek(0)
        return self.log.read()

    def get(self, path, method="GET", body=None, headers=None, timeout=10):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout)
        conn.request(method, path, body=body, headers=headers or {})
        r = conn.getresponse()
        data = r.read()
        conn.close()
        return r.status, dict(r.getheaders()), data

    def raw(self, payload, read_timeout=5.0, chunks=None, pause=0.0):
        """Send raw bytes; return everything the server writes until close."""
        s = socket.create_connection(("127.0.0.1", self.port), timeout=read_timeout)
        try:
            if chunks:
                for c in chunks:
                    s.sendall(c)
                    time.sleep(pause)
            else:
                s.sendall(payload)
        except (BrokenPipeError, ConnectionResetError):
            pass
        out = b""
        try:
            while True:
                d = s.recv(65536)
                if not d:
                    break
                out += d
        except (socket.timeout, ConnectionResetError):
            pass
        finally:
            s.close()
        return out


def status_of(raw):
    line = raw.split(b"\r\n", 1)[0]
    parts = line.split(b" ")
    return int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else None


class HttpServerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.upstream = ThreadingHTTPServer(("127.0.0.1", 0), SlowInventory)
        cls.upstream.daemon_threads = True
        threading.Thread(target=cls.upstream.serve_forever, daemon=True).start()
        os.environ["UPSTREAM_URL"] = f"http://127.0.0.1:{cls.upstream.server_address[1]}/inventory/slow"
        cls.srv = Server({"LLM_FETCH_ALLOW_PRIVATE_NET": "1"})

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()
        cls.upstream.shutdown()

    # ---------------------------------------------------------------- positive

    def test_health(self):
        status, headers, body = self.srv.get("/health")
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(body), {"status": "ok"})
        self.assertIn("application/json", headers["Content-Type"])

    def test_slow_upstream_calls_overlap(self):
        """20 requests each waiting 1 s on an upstream finish in ~1 s, not 20 s,
        and a fast endpoint stays responsive meanwhile."""
        results = []

        def call():
            results.append(self.srv.get("/slow"))

        threads = [threading.Thread(target=call) for _ in range(20)]
        t0 = time.time()
        for t in threads:
            t.start()
        time.sleep(0.3)
        f0 = time.time()
        status, _, _ = self.srv.get("/health")
        fast_latency = time.time() - f0
        for t in threads:
            t.join()
        elapsed = time.time() - t0
        self.assertEqual(status, 200)
        self.assertLess(fast_latency, 0.5, "health check blocked behind slow requests")
        self.assertEqual(len(results), 20)
        for st, _, body in results:
            self.assertEqual(st, 200)
            self.assertEqual(json.loads(body)["sku"], "WIDGET-9")
        self.assertLess(elapsed, 4.0, f"20 slow calls took {elapsed:.1f}s; not concurrent")

    def test_keep_alive_reuses_connection(self):
        conn = http.client.HTTPConnection("127.0.0.1", self.srv.port, timeout=5)
        for i in range(5):
            conn.request("GET", f"/orders/SO-{i}")
            r = conn.getresponse()
            self.assertEqual(r.status, 200)
            self.assertEqual(json.loads(r.read())["id"], f"SO-{i}")
            self.assertEqual(r.getheader("Connection"), "keep-alive")
        conn.close()

    def test_pipelined_requests(self):
        out = self.srv.raw(
            b"GET /orders/A1 HTTP/1.1\r\nHost: x\r\n\r\n"
            b"GET /orders/B2 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        self.assertEqual(out.count(b"HTTP/1.1 200 OK"), 2)
        self.assertLess(out.index(b'"A1"'), out.index(b'"B2"'), "responses out of order")

    def test_create_order_fixed_length(self):
        order = json.dumps({"customer": "ACME-17", "lines": [{"sku": "WIDGET-9", "qty": 3}]}).encode()
        status, headers, body = self.srv.get("/orders", "POST", order, {"Content-Type": "application/json"})
        self.assertEqual(status, 201)
        self.assertEqual(headers["Location"], "/orders/1001")
        self.assertEqual(json.loads(body), {"received": len(order)})

    def test_create_order_chunked(self):
        parts = [b'{"customer":"ACME-17",', b'"lines":[{"sku":"WIDGET-9","qty":3}]}']
        payload = b"".join(b"%x\r\n%s\r\n" % (len(p), p) for p in parts) + b"0\r\n\r\n"
        out = self.srv.raw(b"POST /orders HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n"
                           b"Connection: close\r\n\r\n" + payload)
        self.assertEqual(status_of(out), 201)
        self.assertIn(b'{"received":%d}' % sum(len(p) for p in parts), out)

    def test_chunked_with_extensions_and_trailers(self):
        payload = b"5;sig=abc\r\nhello\r\n0\r\nX-Checksum: 1234\r\n\r\n"
        out = self.srv.raw(b"POST /orders HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n"
                           b"Connection: close\r\n\r\n" + payload)
        self.assertEqual(status_of(out), 201)
        self.assertIn(b'{"received":5}', out)

    def test_expect_100_continue_upload(self):
        body = os.urandom(300 * 1024)  # binary scan of a signed delivery note
        s = socket.create_connection(("127.0.0.1", self.srv.port), timeout=5)
        s.sendall(b"PUT /upload HTTP/1.1\r\nHost: x\r\nContent-Length: %d\r\n"
                  b"Expect: 100-continue\r\nConnection: close\r\n\r\n" % len(body))
        interim = s.recv(1024)
        self.assertTrue(interim.startswith(b"HTTP/1.1 100 Continue"), interim)
        s.sendall(body)
        out = b""
        while True:
            d = s.recv(65536)
            if not d:
                break
            out += d
        s.close()
        self.assertEqual(status_of(out), 200)
        self.assertTrue(out.endswith(str(len(body)).encode()))

    def test_binary_upload_with_nul_bytes(self):
        body = b"\x00\x01PDF\x00" * 1000
        status, _, resp = self.srv.get("/upload", "PUT", body)
        self.assertEqual(status, 200)
        self.assertEqual(resp, str(len(body)).encode())

    def test_fallback_route(self):
        status, _, body = self.srv.get("/no/such/thing")
        self.assertEqual(status, 404)
        self.assertEqual(body, b"no such route")

    # ---------------------------------------------------------------- negative

    def test_oversized_body_rejected_before_handler(self):
        out = self.srv.raw(b"PUT /upload HTTP/1.1\r\nHost: x\r\nContent-Length: 5000000\r\n\r\n")
        self.assertEqual(status_of(out), 413)
        self.assertIn(b"Connection: close", out)

    def test_oversized_chunked_body_rejected(self):
        chunk = b"x" * 65536
        body = b"".join(b"%x\r\n%s\r\n" % (len(chunk), chunk) for _ in range(20)) + b"0\r\n\r\n"
        out = self.srv.raw(b"POST /orders HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n" + body)
        self.assertEqual(status_of(out), 413)

    def test_content_length_and_transfer_encoding_rejected(self):
        out = self.srv.raw(b"POST /orders HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n"
                           b"Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n")
        self.assertEqual(status_of(out), 400)

    def test_conflicting_content_lengths_rejected(self):
        out = self.srv.raw(b"POST /orders HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n"
                           b"Content-Length: 5\r\n\r\nabcde")
        self.assertEqual(status_of(out), 400)

    def test_non_numeric_content_length_rejected(self):
        out = self.srv.raw(b"POST /orders HTTP/1.1\r\nHost: x\r\nContent-Length: 12abc\r\n\r\n")
        self.assertEqual(status_of(out), 400)

    def test_unknown_transfer_coding_rejected(self):
        out = self.srv.raw(b"POST /orders HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip\r\n\r\n")
        self.assertEqual(status_of(out), 501)

    def test_bad_expect_rejected(self):
        out = self.srv.raw(b"PUT /upload HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\nExpect: 200-ok\r\n\r\nabc")
        self.assertEqual(status_of(out), 417)

    def test_oversized_head_rejected(self):
        out = self.srv.raw(b"GET /health HTTP/1.1\r\nHost: x\r\nX-Pad: " + b"a" * 100000 + b"\r\n\r\n")
        self.assertEqual(status_of(out), 431)

    def test_malformed_request_line(self):
        out = self.srv.raw(b"GARBAGE\r\n\r\n")
        self.assertEqual(status_of(out), 400)

    def test_slowloris_head_times_out_without_blocking_others(self):
        holder = {}

        def slow():
            # Partial head, then silence: must be cut off at the 1 s head deadline.
            holder["out"] = self.srv.raw(b"GET /health HTTP/1.1\r\nHost: x\r\n", read_timeout=5)

        t0 = time.time()
        t = threading.Thread(target=slow)
        t.start()
        time.sleep(0.2)
        status, _, _ = self.srv.get("/health")
        self.assertEqual(status, 200, "other clients blocked by a slowloris connection")
        t.join()
        self.assertEqual(status_of(holder["out"]), 408)
        self.assertLess(time.time() - t0, 3.0)

    def test_stalled_body_times_out(self):
        out = self.srv.raw(None, chunks=[b"PUT /upload HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\n",
                                         b"only-ten-b"], pause=0.05, read_timeout=5)
        self.assertEqual(status_of(out), 408)

    def test_truncated_body_rejected(self):
        s = socket.create_connection(("127.0.0.1", self.srv.port), timeout=5)
        s.sendall(b"PUT /upload HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nshort")
        s.shutdown(socket.SHUT_WR)
        out = s.recv(4096)
        s.close()
        self.assertEqual(status_of(out), 400)

    def test_handler_that_never_responds_gets_500(self):
        status, _, _ = self.srv.get("/silent")
        self.assertEqual(status, 500)
        self.assertIn("returned without responding", self.srv.output())

    def test_header_injection_refused(self):
        out = self.srv.raw(b"GET /inject HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        self.assertEqual(status_of(out), 400)
        self.assertNotIn(b"Set-Cookie", out)
        self.assertIn(b"rejected unsafe header", out)

    def test_duplicate_host_rejected(self):
        out = self.srv.raw(b"GET /health HTTP/1.1\r\nHost: a.example\r\nHost: b.example\r\n\r\n")
        self.assertEqual(status_of(out), 400)

    def test_bare_lf_rejected_in_head_and_chunked(self):
        out1 = self.srv.raw(b"GET /health HTTP/1.1\nHost: x\r\n\r\n")
        self.assertEqual(status_of(out1), 400)
        out2 = self.srv.raw(b"GET /health HTTP/1.1\r\nHost: x\n\r\n")
        self.assertEqual(status_of(out2), 400)
        out3 = self.srv.raw(
            b"POST /orders HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\na\r\n0\n\r\n"
        )
        self.assertEqual(status_of(out3), 400)

    def test_ssrf_blocks_loopback_upstream_by_default(self):
        srv = Server({"LLM_FETCH_ALLOW_PRIVATE_NET": "0"})
        try:
            status, _, body = srv.get("/slow")
            self.assertEqual(status, 200)
            self.assertEqual(body, b"")
        finally:
            srv.stop()


class PanicTests(unittest.TestCase):
    """Panicking handlers, on a server of their own.

    A panic unwinds (SPEC-panic-unwinding.md): the route dispatcher's
    method, path and path segments, the handler's locals and the request
    are all released. Under llm-test's sanitizer stage this server runs with
    LeakSanitizer like the others, so any per-panic leak fails the suite."""

    def test_panicking_handler_returns_500_and_server_survives(self):
        srv = Server()
        try:
            status, _, _ = srv.get("/panic")
            self.assertEqual(status, 500)
            status, _, _ = srv.get("/health")
            self.assertEqual(status, 200)
            # Still serving after many panics.
            for _ in range(50):
                self.assertEqual(srv.get("/panic")[0], 500)
            self.assertEqual(srv.get("/health")[0], 200)
            self.assertIn("inventory service returned malformed data", srv.output())
        finally:
            srv.stop()

    @unittest.skipUnless(sys.platform.startswith("linux"), "reads /proc")
    @unittest.skipIf("ASAN_OPTIONS" in os.environ, "AddressSanitizer's quarantine grows by design")
    def test_memory_flat_across_twenty_thousand_panics(self):
        """Resident memory after warm-up stays within 3 % over 20,000
        panicking requests (the runtime before unwinding grew about 9 %)."""
        srv = Server()

        def rss_kb():
            with open(f"/proc/{srv.proc.pid}/status") as f:
                for line in f:
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1])
            raise AssertionError("no VmRSS")

        def burst(n, threads=8):
            errors = []

            def worker(k):
                for _ in range(k):
                    status = srv.get("/panic")[0]
                    if status != 500:
                        errors.append(status)

            ts = [threading.Thread(target=worker, args=(n // threads,)) for _ in range(threads)]
            for t in ts:
                t.start()
            for t in ts:
                t.join()
            self.assertEqual(errors, [])

        idle = []
        try:
            # Hold idle keep-alive connections open across the burst so parked
            # timers sit in CarrierLocal::timers; cancelled timers from finished
            # requests must be removed immediately instead of retaining tasks.
            for _ in range(4):
                s = socket.create_connection(("127.0.0.1", srv.port))
                s.sendall(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
                s.recv(4096)
                idle.append(s)
            burst(10000)  # allocator arenas and cached task stacks settle
            warm = rss_kb()
            burst(20000)
            after = rss_kb()
            self.assertLessEqual(after, warm * 1.03,
                                 f"resident memory grew from {warm} kB to {after} kB")
            self.assertEqual(srv.get("/health")[0], 200)
        finally:
            for s in idle:
                s.close()
            srv.stop()


class ConnectionCapTests(unittest.TestCase):
    def test_connection_cap_applies_backpressure(self):
        srv = Server({"LLM_HTTP_MAX_CONNECTIONS": "4", "LLM_HTTP_IDLE_TIMEOUT_MS": "20000",
                      "LLM_HTTP_HEADER_TIMEOUT_MS": "20000"})
        try:
            idle = []
            for _ in range(4):
                s = socket.create_connection(("127.0.0.1", srv.port))
                s.sendall(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
                s.recv(4096)  # served, now idling in keep-alive
                idle.append(s)
            result = {}

            def fifth():
                result["r"] = srv.get("/health")

            t = threading.Thread(target=fifth)
            t.start()
            t.join(1.0)
            self.assertTrue(t.is_alive(), "5th connection served despite cap of 4")
            idle.pop().close()
            t.join(5.0)
            self.assertFalse(t.is_alive(), "5th connection not served after a slot freed")
            self.assertEqual(result["r"][0], 200)
            for s in idle:
                s.close()
        finally:
            srv.stop()


class ShutdownTests(unittest.TestCase):
    def test_sigterm_drains_in_flight_requests(self):
        upstream = ThreadingHTTPServer(("127.0.0.1", 0), SlowInventory)
        threading.Thread(target=upstream.serve_forever, daemon=True).start()
        srv = Server({
            "UPSTREAM_URL": f"http://127.0.0.1:{upstream.server_address[1]}/x",
            "LLM_FETCH_ALLOW_PRIVATE_NET": "1",
        })
        try:
            result = {}

            def call():
                result["r"] = srv.get("/slow")

            t = threading.Thread(target=call)
            t.start()
            time.sleep(0.3)  # request is now waiting on the upstream
            srv.proc.send_signal(signal.SIGTERM)
            t.join(10)
            self.assertEqual(result["r"][0], 200, "in-flight request was cut off by shutdown")
            self.assertEqual(srv.proc.wait(timeout=10), 0)
            out = srv.output()
            self.assertIn("shutdown complete", out)
            self.assertIn("orders-api stopped", out)
            with self.assertRaises(OSError):
                socket.create_connection(("127.0.0.1", srv.port), timeout=1).close()
        finally:
            srv.stop()
            upstream.shutdown()


class HttpHelpersAndProblemTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.srv = Server()

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()

    def test_cookie_query_bearer_and_encode(self):
        status, _, body = self.srv.get(
            "/inspect?foobar=ignore&foo=val%2B1+space&q=hello+world%21%26%3D",
            headers={
                "Cookie": 'sid_extra=nope; sid = "s_123=abc" ; other=1',
                "Authorization": "beAreR  tok_xyz ",
            },
        )
        self.assertEqual(status, 200)
        self.assertEqual(
            body.decode(),
            "s_123=abc|0|hello world!&=|val+1 space|tok_xyz|0|hello%20world%21%26%3D",
        )

        # Wrong auth scheme, missing cookie, missing query param
        status, _, body = self.srv.get(
            "/inspect?foobar=only",
            headers={"Authorization": "Basic dXNlcjpwYXNz"},
        )
        self.assertEqual(status, 200)
        self.assertEqual(body.decode(), "|0||||0|")

    def test_duplicate_cookie_and_authorization_rejected(self):
        raw = (
            b"GET /inspect HTTP/1.1\r\n"
            b"Host: 127.0.0.1\r\n"
            b"Cookie: sid=first\r\n"
            b"Cookie: sid=second\r\n"
            b"Authorization: Bearer first\r\n"
            b"Authorization: Bearer second\r\n"
            b"Connection: close\r\n\r\n"
        )
        resp = self.srv.raw(raw)
        head, _, body = resp.partition(b"\r\n\r\n")
        self.assertTrue(head.startswith(b"HTTP/1.1 200 "), head)
        self.assertEqual(body.decode(), "|400||||400|")

    def test_form_param_urlencoded_body(self):
        status, _, body = self.srv.get(
            "/form",
            method="POST",
            body=b"foobar=nope&foo=alpha+beta%20gamma&msg=100%25+ok%2Bready",
            headers={"Content-Type": "application/x-www-form-urlencoded"},
        )
        self.assertEqual(status, 200)
        self.assertEqual(body.decode(), "100% ok+ready|alpha beta gamma|")

    def test_problem_rfc9457_headers_body_and_injection_guard(self):
        status, hdrs, body = self.srv.get("/problem?token=secret")
        self.assertEqual(status, 422)
        self.assertEqual(hdrs.get("Content-Type"), "application/problem+json; charset=utf-8")
        self.assertEqual(hdrs.get("Cache-Control"), "no-store")
        self.assertEqual(
            json.loads(body),
            {
                "type": "about:blank",
                "title": "Unprocessable Content",
                "status": 422,
                "detail": "invalid quantity",
                "instance": "/problem",
            },
        )

        status, hdrs, body = self.srv.get("/problem?mode=retry")
        self.assertEqual(status, 429)
        self.assertEqual(hdrs.get("Content-Type"), "application/problem+json; charset=utf-8")
        self.assertEqual(hdrs.get("Cache-Control"), "no-store")
        self.assertEqual(hdrs.get("Retry-After"), "60")
        self.assertEqual(hdrs.get("X-App-Err"), "throttled")
        self.assertEqual(json.loads(body)["title"], "Too Many Requests")

        status, hdrs, body = self.srv.get("/problem?mode=inject")
        self.assertEqual(status, 400)
        self.assertNotIn("Set-Cookie", hdrs)
        self.assertEqual(body, b"rejected problem header")


if __name__ == "__main__":
    unittest.main(verbosity=2)
