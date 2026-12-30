#!/usr/bin/env python3
"""redis component integration tests.

Drives tests/integration/redis/kv_app.llm (KV_APP_BIN) against:
- REDIS_TEST_URL if set, or local valkey-server/redis-server if installed, or
  an in-process RESP2 loopback server on 127.0.0.1:0; plus
- a dedicated rediss:// TLS loopback server (127.0.0.1:0) with generated CA/server
  certificates to verify TLS 1.2+ verify-full and fail-closed cert rejection.
"""
import json
import os
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.parse

sys.path.insert(0, os.path.dirname(__file__))
from test_http_server import Server  # noqa: E402

BIN = os.environ.get("KV_APP_BIN", "target/integration/redis")


def _openssl_bin():
    openssl_dir = os.environ.get("OPENSSL_DIR")
    if openssl_dir:
        cand = os.path.join(openssl_dir, "bin", "openssl")
        if os.path.isfile(cand):
            return cand
    if sys.platform == "darwin":
        for p in ("/opt/homebrew/opt/openssl@3/bin/openssl", "/usr/local/opt/openssl@3/bin/openssl"):
            if os.path.isfile(p):
                return p
    return "openssl"


def gen_tls_certs(cert_dir):
    ossl = _openssl_bin()
    ext = os.path.join(cert_dir, "san.ext")
    with open(ext, "w") as f:
        f.write("subjectAltName=DNS:localhost,IP:127.0.0.1\n")
    # Trusted CA + server leaf
    subprocess.run(
        [ossl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
         "-subj", "/CN=llmlang-redis-ca", "-keyout", "ca.key", "-out", "ca.crt"],
        cwd=cert_dir, check=True, capture_output=True,
    )
    subprocess.run(
        [ossl, "req", "-newkey", "rsa:2048", "-nodes",
         "-subj", "/CN=127.0.0.1", "-keyout", "srv.key", "-out", "srv.csr"],
        cwd=cert_dir, check=True, capture_output=True,
    )
    subprocess.run(
        [ossl, "x509", "-req", "-in", "srv.csr", "-CA", "ca.crt", "-CAkey", "ca.key",
         "-CAcreateserial", "-out", "srv.crt", "-days", "2", "-extfile", ext],
        cwd=cert_dir, check=True, capture_output=True,
    )
    # Unrelated rogue CA for negative fail-closed check
    subprocess.run(
        [ossl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
         "-subj", "/CN=rogue-ca", "-keyout", "rogue.key", "-out", "rogue.crt"],
        cwd=cert_dir, check=True, capture_output=True,
    )


class MiniRespServer:
    def __init__(self, password=None, ssl_ctx=None):
        self.password = password
        self.ssl_ctx = ssl_ctx
        self.lock = threading.Lock()
        self.store = {}  # (db, key) -> (bytes_val, expires_at or None)
        self.hashes = {}  # (db, key) -> dict[bytes, bytes]
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(32)
        self.port = self.sock.getsockname()[1]
        self.stop_ev = threading.Event()
        self.thread = threading.Thread(target=self._accept_loop, daemon=True)
        self.thread.start()

    def stop(self):
        self.stop_ev.set()
        try:
            self.sock.close()
        except OSError:
            pass

    def _accept_loop(self):
        while not self.stop_ev.is_set():
            try:
                conn, _ = self.sock.accept()
            except OSError:
                break
            threading.Thread(target=self._handle_conn, args=(conn,), daemon=True).start()

    def _read_exact(self, rfile, n):
        data = b""
        while len(data) < n:
            chunk = rfile.read(n - len(data))
            if not chunk:
                raise EOFError()
            data += chunk
        return data

    def _read_cmd(self, rfile):
        line = rfile.readline()
        if not line:
            return None
        line = line.rstrip(b"\r\n")
        if not line.startswith(b"*"):
            return line.split()
        argc = int(line[1:])
        args = []
        for _ in range(argc):
            hdr = rfile.readline().rstrip(b"\r\n")
            assert hdr.startswith(b"$"), hdr
            n = int(hdr[1:])
            val = self._read_exact(rfile, n)
            assert self._read_exact(rfile, 2) == b"\r\n"
            args.append(val)
        return args

    def _send_bulk(self, wfile, b):
        if b is None:
            wfile.write(b"$-1\r\n")
        else:
            wfile.write(f"${len(b)}\r\n".encode() + b + b"\r\n")

    def _expire_if_needed(self, db, key):
        entry = self.store.get((db, key))
        if entry is not None:
            _, exp = entry
            if exp is not None and time.time() >= exp:
                del self.store[(db, key)]
                return None
        return entry

    def _handle_conn(self, raw_conn):
        conn = raw_conn
        try:
            if self.ssl_ctx is not None:
                conn = self.ssl_ctx.wrap_socket(raw_conn, server_side=True)
            rfile = conn.makefile("rb")
            wfile = conn.makefile("wb")
            authed = self.password is None
            db = 0
            while not self.stop_ev.is_set():
                args = self._read_cmd(rfile)
                if args is None:
                    break
                cmd = args[0].decode("ascii", "replace").upper()
                if cmd == "AUTH":
                    pw = args[-1].decode("utf-8", "replace")
                    if self.password is None or pw == self.password:
                        authed = True
                        wfile.write(b"+OK\r\n")
                    else:
                        wfile.write(b"-WRONGPASS invalid username-password pair\r\n")
                    wfile.flush()
                    continue
                if not authed:
                    wfile.write(b"-NOAUTH Authentication required.\r\n")
                    wfile.flush()
                    continue
                if cmd == "PING":
                    wfile.write(b"+PONG\r\n")
                elif cmd == "SELECT":
                    db = int(args[1])
                    wfile.write(b"+OK\r\n")
                elif cmd == "SET":
                    k, v = args[1], args[2]
                    exp = None
                    if len(args) >= 5 and args[3].upper() == b"EX":
                        exp = time.time() + int(args[4])
                    with self.lock:
                        self.store[(db, k)] = (v, exp)
                    wfile.write(b"+OK\r\n")
                elif cmd == "GET":
                    with self.lock:
                        entry = self._expire_if_needed(db, args[1])
                    self._send_bulk(wfile, None if entry is None else entry[0])
                elif cmd == "DEL":
                    removed = 0
                    with self.lock:
                        for k in args[1:]:
                            if (db, k) in self.store:
                                del self.store[(db, k)]
                                removed += 1
                            if (db, k) in self.hashes:
                                del self.hashes[(db, k)]
                                removed += 1
                    wfile.write(f":{removed}\r\n".encode())
                elif cmd == "TTL":
                    with self.lock:
                        entry = self._expire_if_needed(db, args[1])
                        if entry is None:
                            wfile.write(b":-2\r\n")
                        elif entry[1] is None:
                            wfile.write(b":-1\r\n")
                        else:
                            wfile.write(f":{max(0, int(entry[1] - time.time()))}\r\n".encode())
                elif cmd == "EXPIRE":
                    secs = int(args[2])
                    with self.lock:
                        entry = self._expire_if_needed(db, args[1])
                        if entry is None:
                            wfile.write(b":0\r\n")
                        else:
                            self.store[(db, args[1])] = (entry[0], time.time() + secs)
                            wfile.write(b":1\r\n")
                elif cmd in ("INCR", "INCRBY"):
                    delta = 1 if cmd == "INCR" else int(args[2])
                    with self.lock:
                        entry = self._expire_if_needed(db, args[1])
                        cur = 0 if entry is None else int(entry[0])
                        nxt = cur + delta
                        exp = None if entry is None else entry[1]
                        self.store[(db, args[1])] = (str(nxt).encode(), exp)
                    wfile.write(f":{nxt}\r\n".encode())
                elif cmd == "HSET":
                    k = args[1]
                    pairs = args[2:]
                    added = 0
                    with self.lock:
                        h = self.hashes.setdefault((db, k), {})
                        for i in range(0, len(pairs), 2):
                            if pairs[i] not in h:
                                added += 1
                            h[pairs[i]] = pairs[i + 1]
                    wfile.write(f":{added}\r\n".encode())
                elif cmd == "HGETALL":
                    with self.lock:
                        h = dict(self.hashes.get((db, args[1]), {}))
                    wfile.write(f"*{len(h) * 2}\r\n".encode())
                    for fk, fv in sorted(h.items()):
                        self._send_bulk(wfile, fk)
                        self._send_bulk(wfile, fv)
                else:
                    wfile.write(f"-ERR unknown command '{cmd}'\r\n".encode())
                wfile.flush()
        except Exception:
            pass
        finally:
            try:
                conn.close()
            except Exception:
                pass


class RedisTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmpdir = tempfile.mkdtemp(prefix="redis-it-")
        gen_tls_certs(cls.tmpdir)
        cls.local_proc = None
        cls.mock_plain = None

        env_url = os.environ.get("REDIS_TEST_URL")
        if env_url:
            cls.plain_url = env_url
        else:
            cls.mock_plain = MiniRespServer(password="s@cret/1")
            cls.plain_url = f"redis://default:s%40cret%2F1@127.0.0.1:{cls.mock_plain.port}/1"

        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.minimum_version = ssl.TLSVersion.TLSv1_2
        ctx.load_cert_chain(
            os.path.join(cls.tmpdir, "srv.crt"),
            os.path.join(cls.tmpdir, "srv.key"),
        )
        cls.mock_tls = MiniRespServer(password="tlssecret", ssl_ctx=ctx)
        cls.ca_crt = os.path.join(cls.tmpdir, "ca.crt")
        cls.rogue_crt = os.path.join(cls.tmpdir, "rogue.crt")
        cls.tls_url = (
            f"rediss://:tlssecret@127.0.0.1:{cls.mock_tls.port}/0"
            f"?sslmode=verify-full&sslrootcert={urllib.parse.quote(cls.ca_crt)}"
        )
        cls.bad_tls_url = (
            f"rediss://:tlssecret@127.0.0.1:{cls.mock_tls.port}/0"
            f"?sslmode=verify-full&sslrootcert={urllib.parse.quote(cls.rogue_crt)}"
        )

        cls.srv = Server(
            {"APP_PORT": "0", "REDIS_URL": cls.plain_url},
            bin_path=BIN,
            port_var="APP_PORT",
        )

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()
        if cls.mock_plain is not None:
            cls.mock_plain.stop()
        cls.mock_tls.stop()
        shutil.rmtree(cls.tmpdir, ignore_errors=True)

    def test_01_ping_and_kv_lifecycle(self):
        st, _, b = self.srv.get("/ping")
        self.assertEqual((st, b), (200, b"1"))

        st, _, b = self.srv.get("/set?k=k1&ttl=1", "POST", body="hello")
        self.assertEqual((st, b), (200, b"1"))

        st, _, b = self.srv.get("/get?k=k1")
        self.assertEqual((st, b), (200, b"hello"))

        st, _, ttl_b = self.srv.get("/ttl?k=k1")
        self.assertEqual(st, 200)
        self.assertGreaterEqual(int(ttl_b), 0)

        st, _, b = self.srv.get("/expire?k=k1", "POST")
        self.assertEqual((st, b), (200, b"1"))

        st, _, b = self.srv.get("/del?k=k1", "POST")
        self.assertEqual((st, b), (200, b"1"))

        st, _, _ = self.srv.get("/get?k=k1")
        self.assertEqual(st, 404)

    def test_02_crlf_injection_resistance_and_bytes(self):
        evil = "line1\r\nDEL k1\r\n"
        st, _, _ = self.srv.get("/set-bytes?k=raw1", "POST", body=evil)
        self.assertEqual(st, 200)
        st, _, b = self.srv.get("/get-bytes?k=raw1")
        self.assertEqual((st, b), (200, evil.encode()))

    def test_03_incr_and_db_exec_query(self):
        st, _, b = self.srv.get("/incr?k=cnt", "POST")
        self.assertEqual((st, b), (200, b"5"))
        st, _, b = self.srv.get("/incr?k=cnt", "POST")
        self.assertEqual((st, b), (200, b"10"))

        st, _, b = self.srv.get("/db-exec-set?k=dk&v=dv", "POST")
        self.assertEqual((st, b), (200, b"1"))
        st, _, b = self.srv.get("/get?k=dk")
        self.assertEqual((st, b), (200, b"dv"))

        st, _, _ = self.srv.get("/db-exec-hset", "POST")
        self.assertEqual(st, 200)
        st, _, b = self.srv.get("/db-query-hash?k=h:1")
        self.assertEqual(st, 200)
        doc = json.loads(b)
        self.assertEqual(doc["field"], ["a", "b"])
        self.assertEqual(doc["value"], ["alpha", "beta"])

    def test_04_tls_verify_full_and_fail_closed(self):
        uq = urllib.parse.quote(self.tls_url, safe="")
        st, _, b = self.srv.get(f"/ping?url={uq}")
        self.assertEqual((st, b), (200, b"1"))

        bad_uq = urllib.parse.quote(self.bad_tls_url, safe="")
        st, _, _ = self.srv.get(f"/ping?url={bad_uq}")
        self.assertEqual(st, 503)

    def test_05_pool_stats(self):
        st, _, b = self.srv.get("/stats")
        self.assertEqual(st, 200, msg=b)
        stats = json.loads(b)
        self.assertGreaterEqual(stats["created"], 1)
        self.assertIn("max", stats)
        self.assertNotIn(b"cret", b)


if __name__ == "__main__":
    unittest.main(verbosity=2)
