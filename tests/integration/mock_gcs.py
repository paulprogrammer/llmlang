"""Mock Google Cloud Storage JSON API, OAuth token endpoint and metadata
server for the store_gcs tests. Standard library only.

Implements what store_gcs uses: media and resumable uploads, object get
(with Range), metadata, list (with paging), delete, the JWT-bearer token
grant (verifying the assertion signature with the service-account public
key) and the GCE metadata token endpoint. Faults are injected through
attributes: fail_next (503 for N storage requests), fail_chunks (503 for N
resumable chunk PUTs), drop_chunks (close the socket mid-chunk), corrupt_next
(report a wrong crc32c), revoke (reject the current token once).

Objects carry GCS-style generations that change on every write; media GETs
honor ifGenerationMatch (412) and suffix ranges (bytes=-N). hold_range_after
= N makes ranged read number N+1 wait until release_ranges() is called
(range_held is set while it waits), so a test can replace an object in the
middle of a streaming read deterministically.
"""
import base64
import json
import os
import sys
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(__file__))

_T = []
for i in range(256):
    c = i
    for _ in range(8):
        c = (c >> 1) ^ 0x82F63B78 if c & 1 else c >> 1
    _T.append(c)


def crc32c(data):
    c = 0xFFFFFFFF
    for b in data:
        c = (c >> 8) ^ _T[(c ^ b) & 0xFF]
    return c ^ 0xFFFFFFFF


def crc_b64(data):
    return base64.b64encode(crc32c(data).to_bytes(4, "big")).decode()


class _Objects(dict):
    """(bucket, name) -> (bytes, content_type), with a generation per write."""

    def __init__(self):
        super().__init__()
        self.gens = {}
        self._next = 1765800000000000  # microsecond-style, like GCS

    def __setitem__(self, k, v):
        self._next += 1
        self.gens[k] = self._next
        super().__setitem__(k, v)

    def __delitem__(self, k):
        self.gens.pop(k, None)
        super().__delitem__(k)


class MockGCS:
    def __init__(self, sa_key=None):
        self.sa_key = sa_key  # jose_keys.Key used to verify assertions
        self.objects = _Objects()  # (bucket, name) -> (bytes, content_type)
        self.hold_range_after = None
        self.ranged_reads = 0
        self.range_held = threading.Event()
        self._range_gate = threading.Event()
        self.sessions = {}
        self.tokens = set()
        self.token_grants = 0
        self.metadata_grants = 0
        self.requests = []
        self.fail_next = 0
        self.fail_chunks = 0
        self.drop_chunks = 0
        self.corrupt_next = 0
        self.revoke = False
        self.lock = threading.Lock()
        gcs = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def body(self):
                n = int(self.headers.get("Content-Length") or 0)
                return self.rfile.read(n) if n else b""

            def send(self, status, payload=b"", ctype="application/json", headers=None):
                if isinstance(payload, (dict, list)):
                    payload = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(payload)))
                for k, v in (headers or {}).items():
                    self.send_header(k, v)
                self.end_headers()
                self.wfile.write(payload)

            def authorized(self):
                auth = self.headers.get("Authorization", "")
                tok = auth[7:] if auth.startswith("Bearer ") else None
                with gcs.lock:
                    if gcs.revoke and tok in gcs.tokens:
                        gcs.revoke = False
                        gcs.tokens.discard(tok)
                    ok = tok in gcs.tokens
                if not ok:
                    self.send(401, {"error": {"code": 401, "message": "Invalid Credentials"}})
                return ok

            def injected_failure(self):
                with gcs.lock:
                    if gcs.fail_next > 0:
                        gcs.fail_next -= 1
                        fail = True
                    else:
                        fail = False
                if fail:
                    self.send(503, {"error": {"code": 503, "message": "Backend Error"}})
                return fail

            def object_json(self, bucket, name):
                data, ctype = gcs.objects[(bucket, name)]
                crc = crc_b64(data)
                with gcs.lock:
                    if gcs.corrupt_next:
                        gcs.corrupt_next -= 1
                        crc = "AAAAAA=="
                return {"kind": "storage#object", "bucket": bucket, "name": name, "size": str(len(data)),
                        "contentType": ctype, "crc32c": crc,
                        "generation": str(gcs.objects.gens[(bucket, name)])}

            def route(self, method):
                u = urllib.parse.urlsplit(self.path)
                q = dict(urllib.parse.parse_qsl(u.query, keep_blank_values=True))
                parts = u.path.split("/")
                gcs.requests.append((method, u.path, q))
                body = self.body() if method in ("POST", "PUT") else b""

                if u.path == "/token" and method == "POST":
                    return self.token_grant(body)
                if u.path == "/computeMetadata/v1/instance/service-accounts/default/token":
                    if self.headers.get("Metadata-Flavor") != "Google":
                        return self.send(403, {"error": "missing Metadata-Flavor"})
                    return self.issue_token(metadata=True)

                if u.path.startswith("/upload/session/") and method == "PUT":
                    return self.session_put(parts[-1], body)
                if not self.authorized() or self.injected_failure():
                    return
                # /upload/storage/v1/b/{bucket}/o
                if u.path.startswith("/upload/storage/v1/b/") and method == "POST":
                    bucket = parts[5]
                    name = q.get("name", "")
                    if q.get("uploadType") == "media":
                        gcs.objects[(bucket, name)] = (body, self.headers.get("Content-Type", "application/octet-stream"))
                        return self.send(200, self.object_json(bucket, name))
                    if q.get("uploadType") == "resumable":
                        sid = os.urandom(8).hex()
                        gcs.sessions[sid] = {"bucket": bucket, "name": name, "data": b"",
                                             "total": int(self.headers.get("X-Upload-Content-Length", "-1")),
                                             "ctype": self.headers.get("X-Upload-Content-Type", "application/octet-stream")}
                        port = self.server.server_address[1]
                        return self.send(200, b"", headers={"Location": f"http://127.0.0.1:{port}/upload/session/{sid}"})
                    return self.send(400, {"error": {"message": "bad uploadType"}})
                # /storage/v1/b/{bucket}/o[/{object}]
                if u.path.startswith("/storage/v1/b/"):
                    bucket = parts[4]
                    if len(parts) == 6 and method == "GET":
                        return self.list_objects(bucket, q)
                    name = urllib.parse.unquote("/".join(parts[6:]))
                    key = (bucket, name)
                    if key not in gcs.objects:
                        return self.send(404, {"error": {"code": 404, "message": "No such object: " + name}})
                    if method == "DELETE":
                        del gcs.objects[key]
                        return self.send(204, b"")
                    if q.get("alt") == "media":
                        rng = self.headers.get("Range")
                        if rng:
                            with gcs.lock:
                                gcs.ranged_reads += 1
                                hold = gcs.hold_range_after is not None and gcs.ranged_reads == gcs.hold_range_after + 1
                            if hold:
                                gcs.range_held.set()
                                gcs._range_gate.wait(10)
                        if key not in gcs.objects:
                            return self.send(404, {"error": {"code": 404, "message": "No such object: " + name}})
                        data, ctype = gcs.objects[key]
                        want = q.get("ifGenerationMatch")
                        if want is not None and want != str(gcs.objects.gens[key]):
                            return self.send(412, {"error": {"code": 412, "message": "Precondition Failed"}})
                        if rng:
                            a, b = rng[6:].split("-")
                            if a == "":  # suffix: the last b bytes
                                n = int(b)
                                if n == 0 or not data:
                                    return self.send(416, b"")
                                return self.send(206, data[-n:], ctype)
                            a = int(a)
                            b = int(b) if b else len(data) - 1
                            if a >= len(data):
                                return self.send(416, b"")
                            return self.send(206, data[a:b + 1], ctype)
                        return self.send(200, data, ctype)
                    return self.send(200, self.object_json(bucket, name))
                return self.send(404, {"error": {"message": "unknown path " + u.path}})

            def list_objects(self, bucket, q):
                prefix = q.get("prefix", "")
                names = sorted(n for (b, n) in gcs.objects if b == bucket and n.startswith(prefix))
                start = q.get("pageToken", "")
                if start:
                    names = [n for n in names if n > start]
                maxr = int(q.get("maxResults", "1000"))
                page = names[:maxr]
                out = {"kind": "storage#objects",
                       "items": [{"name": n, "size": str(len(gcs.objects[(bucket, n)][0]))} for n in page]}
                if len(names) > maxr:
                    out["nextPageToken"] = page[-1]
                return self.send(200, out)

            def session_put(self, sid, body):
                s = gcs.sessions.get(sid)
                if not s:
                    return self.send(404, {"error": {"message": "no such session"}})
                cr = self.headers.get("Content-Range", "")
                if cr.startswith("bytes */"):
                    if len(s["data"]) == s["total"]:
                        return self.finish_session(s)
                    hdr = {"Range": f"bytes=0-{len(s['data']) - 1}"} if s["data"] else {}
                    return self.send(308, b"", headers=hdr)
                with gcs.lock:
                    if gcs.drop_chunks > 0:
                        gcs.drop_chunks -= 1
                        drop = True
                    elif gcs.fail_chunks > 0:
                        gcs.fail_chunks -= 1
                        drop = None
                    else:
                        drop = False
                if drop:
                    # Keep half the chunk (as if partially received), then vanish.
                    rng, _ = cr[6:].split("/")
                    a = int(rng.split("-")[0])
                    if a == len(s["data"]):
                        s["data"] += body[:len(body) // 2 // 262144 * 262144]
                    self.close_connection = True
                    self.connection.shutdown(2)
                    return
                if drop is None:
                    return self.send(503, {"error": {"message": "Backend Error"}})
                rng, total = cr[6:].split("/")
                a, b = (int(x) for x in rng.split("-"))
                if a != len(s["data"]):
                    return self.send(400, {"error": {"message": f"offset {a} != committed {len(s['data'])}"}})
                s["data"] += body
                if len(s["data"]) >= int(total):
                    return self.finish_session(s)
                return self.send(308, b"", headers={"Range": f"bytes=0-{len(s['data']) - 1}"})

            def finish_session(self, s):
                gcs.objects[(s["bucket"], s["name"])] = (s["data"], s["ctype"])
                return self.send(200, self.object_json(s["bucket"], s["name"]))

            def token_grant(self, body):
                form = dict(urllib.parse.parse_qsl(body.decode()))
                if form.get("grant_type") != "urn:ietf:params:oauth:grant-type:jwt-bearer":
                    return self.send(400, {"error": "unsupported_grant_type"})
                assertion = form.get("assertion", "")
                try:
                    h, p, sgn = assertion.split(".")
                    pad = lambda x: x + "=" * (-len(x) % 4)
                    claims = json.loads(base64.urlsafe_b64decode(pad(p)))
                    sig = base64.urlsafe_b64decode(pad(sgn))
                except Exception:
                    return self.send(400, {"error": "invalid_grant"})
                if gcs.sa_key and not gcs.sa_key.verify(f"{h}.{p}".encode(), sig):
                    return self.send(400, {"error": "invalid_grant", "error_description": "Invalid JWT Signature."})
                if "devstorage" not in claims.get("scope", "") or claims.get("exp", 0) < time.time():
                    return self.send(400, {"error": "invalid_grant"})
                return self.issue_token(metadata=False)

            def issue_token(self, metadata):
                tok = "ya29." + os.urandom(12).hex()
                with gcs.lock:
                    gcs.tokens.add(tok)
                    if metadata:
                        gcs.metadata_grants += 1
                    else:
                        gcs.token_grants += 1
                return self.send(200, {"access_token": tok, "expires_in": 3599, "token_type": "Bearer"})

            def do_GET(self):
                self.route("GET")

            def do_POST(self):
                self.route("POST")

            def do_PUT(self):
                self.route("PUT")

            def do_DELETE(self):
                self.route("DELETE")

        class Quiet(ThreadingHTTPServer):
            def handle_error(self, request, client_address):
                if not isinstance(sys.exc_info()[1], (ConnectionError, BrokenPipeError)):
                    super().handle_error(request, client_address)

        self.httpd = Quiet(("127.0.0.1", 0), H)
        self.httpd.daemon_threads = True
        self.port = self.httpd.server_address[1]
        self.base = f"http://127.0.0.1:{self.port}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def write_key_file(self, path, key):
        with open(path, "w") as f:
            json.dump({"type": "service_account", "project_id": "acme-prod", "private_key_id": key.kid,
                       "private_key": key.pem().decode(), "client_email": "invoices@acme-prod.iam.gserviceaccount.com",
                       "token_uri": self.base + "/token"}, f)

    def release_ranges(self):
        """Lets a read held by hold_range_after continue."""
        self._range_gate.set()

    def stop(self):
        self.httpd.shutdown()
