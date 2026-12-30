#!/usr/bin/env python3
"""mongodb component integration tests.

Drives tests/integration/mongodb/doc_app.llm (DOC_APP_BIN) against:
- MONGODB_TEST_URL if set; or
- an in-process OP_MSG + BSON + SCRAM-SHA-256 loopback server on 127.0.0.1:0; plus
- a TLS-enabled OP_MSG loopback server (127.0.0.1:0) verifying TLS 1.2+
  verify-full certificate checking and fail-closed rejection of rogue CAs.
"""
import base64
import hashlib
import hmac
import json
import os
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.parse

sys.path.insert(0, os.path.dirname(__file__))
from test_http_server import Server  # noqa: E402
from test_redis import gen_tls_certs  # noqa: E402

BIN = os.environ.get("DOC_APP_BIN", "target/integration/mongodb")


# --- Minimal BSON codec for loopback mock server ----------------------------

def _cstr(b, pos):
    end = b.index(b"\x00", pos)
    return b[pos:end].decode("utf-8"), end + 1


def decode_bson(buf, pos=0):
    total = struct.unpack_from("<i", buf, pos)[0]
    end = pos + total
    p = pos + 4
    out = {}
    while p < end - 1:
        tag = buf[p]
        p += 1
        key, p = _cstr(buf, p)
        if tag == 0x01:
            val = struct.unpack_from("<d", buf, p)[0]; p += 8
        elif tag == 0x02:
            slen = struct.unpack_from("<i", buf, p)[0]; p += 4
            val = buf[p:p + slen - 1].decode("utf-8"); p += slen
        elif tag == 0x03:
            val, p = decode_bson(buf, p)
        elif tag == 0x04:
            sub, p = decode_bson(buf, p)
            val = [sub[k] for k in sorted(sub.keys(), key=lambda x: int(x))]
        elif tag == 0x05:
            blen = struct.unpack_from("<i", buf, p)[0]; p += 5
            val = bytes(buf[p:p + blen]); p += blen
        elif tag == 0x07:
            val = buf[p:p + 12]; p += 12
        elif tag == 0x08:
            val = bool(buf[p]); p += 1
        elif tag == 0x0A:
            val = None
        elif tag == 0x10:
            val = struct.unpack_from("<i", buf, p)[0]; p += 4
        elif tag == 0x12:
            val = struct.unpack_from("<q", buf, p)[0]; p += 8
        else:
            raise ValueError(f"unsupported bson tag {tag:#x}")
        out[key] = val
    return out, end


def encode_bson(doc):
    body = bytearray()
    for k, v in doc.items():
        kb = k.encode("utf-8") + b"\x00"
        if v is None:
            body.append(0x0A); body += kb
        elif isinstance(v, bool):
            body.append(0x08); body += kb + bytes([1 if v else 0])
        elif isinstance(v, int):
            if -2147483648 <= v <= 2147483647:
                body.append(0x10); body += kb + struct.pack("<i", v)
            else:
                body.append(0x12); body += kb + struct.pack("<q", v)
        elif isinstance(v, float):
            body.append(0x01); body += kb + struct.pack("<d", v)
        elif isinstance(v, str):
            sb = v.encode("utf-8") + b"\x00"
            body.append(0x02); body += kb + struct.pack("<i", len(sb)) + sb
        elif isinstance(v, bytes):
            body.append(0x05); body += kb + struct.pack("<iB", len(v), 0) + v
        elif isinstance(v, dict):
            sub = encode_bson(v)
            body.append(0x03); body += kb + sub
        elif isinstance(v, list):
            sub = encode_bson({str(i): x for i, x in enumerate(v)})
            body.append(0x04); body += kb + sub
        else:
            raise TypeError(f"unsupported type {type(v)}")
    body.append(0)
    return struct.pack("<i", len(body) + 4) + bytes(body)


def match_filter(doc, filt):
    for k, v in filt.items():
        if isinstance(v, dict):
            raise RuntimeError("unexpected operator query on literal string parameter test")
        if doc.get(k) != v:
            return False
    return True


class MiniMongoServer:
    def __init__(self, username=None, password=None, ssl_ctx=None):
        self.username = username
        self.password = password
        self.ssl_ctx = ssl_ctx
        self.lock = threading.Lock()
        self.docs = []
        self.cursors = {}
        self.next_cursor_id = 100
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(32)
        self.port = self.sock.getsockname()[1]
        self.stop_ev = threading.Event()
        threading.Thread(target=self._accept_loop, daemon=True).start()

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

    def _recv_exact(self, s, n):
        buf = bytearray()
        while len(buf) < n:
            chunk = s.recv(n - len(buf))
            if not chunk:
                raise EOFError()
            buf += chunk
        return bytes(buf)

    def _send_reply(self, s, req_id, doc):
        payload = struct.pack("<I", 0) + b"\x00" + encode_bson(doc)
        hdr = struct.pack("<iiii", 16 + len(payload), 1, req_id, 2013)
        s.sendall(hdr + payload)

    def _handle_conn(self, raw_conn):
        conn = raw_conn
        scram_state = {}
        authed = self.username is None
        try:
            if self.ssl_ctx is not None:
                conn = self.ssl_ctx.wrap_socket(raw_conn, server_side=True)
            while not self.stop_ev.is_set():
                hdr = self._recv_exact(conn, 16)
                total_len, req_id, _resp_to, opcode = struct.unpack("<iiii", hdr)
                assert opcode == 2013
                payload = self._recv_exact(conn, total_len - 16)
                assert payload[4] == 0
                cmd, _ = decode_bson(payload, 5)
                db_name = cmd.get("$db", "admin")

                if "hello" in cmd or "ismaster" in cmd or "isMaster" in cmd:
                    self._send_reply(conn, req_id, {"ok": 1.0, "maxWireVersion": 21})
                    continue
                if "ping" in cmd:
                    self._send_reply(conn, req_id, {"ok": 1.0})
                    continue

                if "saslStart" in cmd:
                    cfirst = cmd["payload"].decode("utf-8")
                    assert cfirst.startswith("n,,")
                    bare = cfirst[3:]
                    parts = dict(p.split("=", 1) for p in bare.split(","))
                    if parts.get("n") != self.username:
                        self._send_reply(conn, req_id, {"ok": 0.0, "code": 18, "errmsg": "Authentication failed"})
                        continue
                    srv_nonce = parts["r"] + "SRVN"
                    salt = b"llmlang-mongo-salt"
                    iters = 4096
                    sfirst = f"r={srv_nonce},s={base64.b64encode(salt).decode()},i={iters}"
                    scram_state[1] = (bare, sfirst, salt, iters)
                    self._send_reply(conn, req_id, {
                        "ok": 1.0, "conversationId": 1, "done": False,
                        "payload": sfirst.encode(),
                    })
                    continue

                if "saslContinue" in cmd:
                    cid = cmd["conversationId"]
                    bare, sfirst, salt, iters = scram_state.pop(cid)
                    cfinal = cmd["payload"].decode("utf-8")
                    wo_p, p_part = cfinal.rsplit(",p=", 1)
                    auth_msg = f"{bare},{sfirst},{wo_p}".encode()
                    salted = hashlib.pbkdf2_hmac("sha256", self.password.encode(), salt, iters, 32)
                    ckey = hmac.new(salted, b"Client Key", hashlib.sha256).digest()
                    skey = hashlib.sha256(ckey).digest()
                    csig = hmac.new(skey, auth_msg, hashlib.sha256).digest()
                    expected_p = bytes(a ^ b for a, b in zip(ckey, csig))
                    got_p = base64.b64decode(p_part)
                    if not hmac.compare_digest(expected_p, got_p):
                        self._send_reply(conn, req_id, {"ok": 0.0, "code": 18, "errmsg": "Authentication failed"})
                        continue
                    srv_key = hmac.new(salted, b"Server Key", hashlib.sha256).digest()
                    srv_sig = hmac.new(srv_key, auth_msg, hashlib.sha256).digest()
                    authed = True
                    self._send_reply(conn, req_id, {
                        "ok": 1.0, "conversationId": cid, "done": True,
                        "payload": f"v={base64.b64encode(srv_sig).decode()}".encode(),
                    })
                    continue

                if not authed:
                    self._send_reply(conn, req_id, {"ok": 0.0, "code": 13, "errmsg": "Unauthorized"})
                    continue

                if "insert" in cmd:
                    new_docs = cmd["documents"]
                    dup_err = None
                    with self.lock:
                        for d in new_docs:
                            if "_id" in d and any(x.get("_id") == d["_id"] for x in self.docs):
                                dup_err = {"index": 0, "code": 11000, "errmsg": "E11000 duplicate key"}
                                break
                        if dup_err is None:
                            self.docs.extend(new_docs)
                    if dup_err is not None:
                        self._send_reply(conn, req_id, {"ok": 1.0, "n": 0, "writeErrors": [dup_err]})
                    else:
                        self._send_reply(conn, req_id, {"ok": 1.0, "n": len(new_docs)})
                elif "find" in cmd:
                    coll = cmd["find"]
                    filt = cmd.get("filter", {})
                    batch_sz = max(1, int(cmd.get("batchSize", 100)))
                    with self.lock:
                        matched = [dict(d) for d in self.docs if match_filter(d, filt)]
                    first = matched[:batch_sz]
                    rest = matched[batch_sz:]
                    if rest:
                        with self.lock:
                            cid = self.next_cursor_id
                            self.next_cursor_id += 1
                            self.cursors[cid] = (rest, batch_sz)
                    else:
                        cid = 0
                    self._send_reply(conn, req_id, {
                        "ok": 1.0,
                        "cursor": {"id": cid, "ns": f"{db_name}.{coll}", "firstBatch": first},
                    })
                elif "getMore" in cmd:
                    cid = int(cmd["getMore"])
                    coll = cmd.get("collection", "")
                    with self.lock:
                        rem, batch_sz = self.cursors.pop(cid, ([], 100))
                        nxt = rem[:batch_sz]
                        tail = rem[batch_sz:]
                        if tail:
                            self.cursors[cid] = (tail, batch_sz)
                            out_id = cid
                        else:
                            out_id = 0
                    self._send_reply(conn, req_id, {
                        "ok": 1.0,
                        "cursor": {"id": out_id, "ns": f"{db_name}.{coll}", "nextBatch": nxt},
                    })
                elif "killCursors" in cmd:
                    with self.lock:
                        for cid in cmd.get("cursors", []):
                            self.cursors.pop(int(cid), None)
                    self._send_reply(conn, req_id, {"ok": 1.0})
                elif "update" in cmd:
                    modified = 0
                    with self.lock:
                        for spec in cmd.get("updates", []):
                            filt = spec.get("q", {})
                            upd = spec.get("u", {})
                            fields = upd.get("$set", {})
                            for d in self.docs:
                                if match_filter(d, filt):
                                    d.update(fields)
                                    modified += 1
                    self._send_reply(conn, req_id, {"ok": 1.0, "n": modified, "nModified": modified})
                elif "delete" in cmd:
                    deleted = 0
                    with self.lock:
                        for spec in cmd.get("deletes", []):
                            filt = spec.get("q", {})
                            kept = []
                            for d in self.docs:
                                if match_filter(d, filt):
                                    deleted += 1
                                else:
                                    kept.append(d)
                            self.docs = kept
                    self._send_reply(conn, req_id, {"ok": 1.0, "n": deleted})
                elif "count" in cmd:
                    with self.lock:
                        n = len(self.docs)
                    self._send_reply(conn, req_id, {"ok": 1.0, "n": n})
                else:
                    self._send_reply(conn, req_id, {"ok": 0.0, "code": 59, "errmsg": "unknown command"})
        except Exception:
            pass
        finally:
            try:
                conn.close()
            except Exception:
                pass


class MongoTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmpdir = tempfile.mkdtemp(prefix="mongo-it-")
        gen_tls_certs(cls.tmpdir)
        cls.mock_plain = None

        env_url = os.environ.get("MONGODB_TEST_URL")
        if env_url:
            cls.plain_url = env_url
        else:
            cls.mock_plain = MiniMongoServer(username="app", password="s3cret/pass")
            cls.plain_url = f"mongodb://app:s3cret%2Fpass@127.0.0.1:{cls.mock_plain.port}/ledger?authSource=admin"

        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.minimum_version = ssl.TLSVersion.TLSv1_2
        ctx.load_cert_chain(
            os.path.join(cls.tmpdir, "srv.crt"),
            os.path.join(cls.tmpdir, "srv.key"),
        )
        cls.mock_tls = MiniMongoServer(username="tlsuser", password="tlspass", ssl_ctx=ctx)
        ca_crt = os.path.join(cls.tmpdir, "ca.crt")
        rogue_crt = os.path.join(cls.tmpdir, "rogue.crt")
        cls.tls_url = (
            f"mongodb://tlsuser:tlspass@127.0.0.1:{cls.mock_tls.port}/ledger"
            f"?tls=true&authSource=admin&tlsCAFile={urllib.parse.quote(ca_crt)}"
        )
        cls.bad_tls_url = (
            f"mongodb://tlsuser:tlspass@127.0.0.1:{cls.mock_tls.port}/ledger"
            f"?tls=true&authSource=admin&tlsCAFile={urllib.parse.quote(rogue_crt)}"
        )

        cls.srv = Server(
            {"APP_PORT": "0", "MONGODB_URL": cls.plain_url},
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

    def test_01_ping_and_crud(self):
        st, _, b = self.srv.get("/ping")
        self.assertEqual((st, b), (200, b"1"))

        for idx, (nm, age, score) in enumerate([("alice", 30, 1.5), ("bob", 25, 2.5), ("carol", 40, 3.5)]):
            doc = json.dumps({"_id": f"u{idx}", "name": nm, "age": age, "score": score})
            st, _, b = self.srv.get("/insert", "POST", body=doc)
            self.assertEqual((st, b), (200, b"1"))

        # Duplicate key must map Mongo error 11000 -> HTTP 409
        st, _, _ = self.srv.get("/insert", "POST", body=json.dumps({"_id": "u0", "name": "dup"}))
        self.assertEqual(st, 409)

        # db query with batchSize=2 exercises cursor.firstBatch + getMore and typed SoA projection
        st, _, b = self.srv.get("/db-query-soa")
        self.assertEqual(st, 200)
        soa = json.loads(b)
        self.assertEqual(soa["name"], ["alice", "bob", "carol"])
        self.assertEqual(soa["age"], [30, 25, 40])
        self.assertEqual(soa["score"], [1.5, 2.5, 3.5])

        # find_json
        st, _, b = self.srv.get("/find?filter=" + urllib.parse.quote('{"name":"bob"}'))
        self.assertEqual(st, 200)
        found = json.loads(b)
        self.assertEqual(len(found), 1)
        self.assertEqual(found[0]["age"], 25)

        # update_many
        st, _, b = self.srv.get(
            "/update?filter=" + urllib.parse.quote('{"name":"bob"}')
            + "&update=" + urllib.parse.quote('{"$set":{"age":26}}'),
            "POST",
        )
        self.assertEqual((st, b), (200, b"1"))

        # command
        st, _, b = self.srv.get("/command", "POST", body='{"count": "users"}')
        self.assertEqual(st, 200)
        self.assertEqual(json.loads(b)["n"], 3)

        # delete_many
        st, _, b = self.srv.get("/delete?filter=" + urllib.parse.quote('{"name":"bob"}'), "POST")
        self.assertEqual((st, b), (200, b"1"))

    def test_02_nosql_injection_resistance(self):
        evil_name = '{"$ne": null}'
        uq = urllib.parse.quote(evil_name, safe="")
        st, _, b = self.srv.get(f"/db-insert-param?name={uq}", "POST")
        self.assertEqual((st, b), (200, b"1"))

        # Must match ONLY the literal string '{"$ne": null}', NOT all documents.
        st, _, b = self.srv.get(f"/db-query-soa?name={uq}")
        self.assertEqual(st, 200)
        soa = json.loads(b)
        self.assertEqual(soa["name"], [evil_name])
        self.assertEqual(soa["age"], [33])
        self.assertEqual(soa["score"], [9.5])

    def test_03_tls_verify_full_and_fail_closed(self):
        uq = urllib.parse.quote(self.tls_url, safe="")
        st, _, b = self.srv.get(f"/ping?url={uq}")
        self.assertEqual((st, b), (200, b"1"))

        bad_uq = urllib.parse.quote(self.bad_tls_url, safe="")
        st, _, _ = self.srv.get(f"/ping?url={bad_uq}")
        self.assertEqual(st, 503)

    def test_04_pool_stats(self):
        st, _, b = self.srv.get("/stats")
        self.assertEqual(st, 200, msg=b)
        stats = json.loads(b)
        self.assertGreaterEqual(stats["created"], 1)
        self.assertIn("max", stats)
        self.assertNotIn(b"s3cret", b)


if __name__ == "__main__":
    unittest.main(verbosity=2)
