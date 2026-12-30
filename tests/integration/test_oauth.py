#!/usr/bin/env python3
"""oauth component integration tests.

Drives tests/integration/oauth/oauth_app.llm (path in OAUTH_API_BIN) against a
local mock OIDC / OAuth 2.0 Identity Provider bound strictly to 127.0.0.1.
"""
import base64
import concurrent.futures
import hashlib
import json
import os
import sys
import threading
import time
import unittest
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(__file__))
from jose_keys import Key, b64url, make_jwt  # noqa: E402
from test_http_server import Server  # noqa: E402

BIN = os.environ.get("OAUTH_API_BIN", "target/integration/oauth")


class MockOAuthIdP:
    def __init__(self, sa_key):
        self.oidc_key = Key("RSA", "oidc-rsa-1")
        self.sa_key = sa_key
        self.lock = threading.Lock()
        self.counts = {"discovery": 0, "jwks": 0, "token": 0}
        self.discovery_issuer_override = None
        self.expected_code_challenge = None
        self.token_ttl = 120
        self.cc_seq = 0
        self.refresh_seq = 0
        self.expected_refresh_token = "rt-initial"
        idp = self

        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def send_json(self, obj, status=200, max_age=3600):
                body = json.dumps(obj).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Cache-Control", f"public, max-age={max_age}")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                if self.path == "/oidc/.well-known/openid-configuration":
                    with idp.lock:
                        idp.counts["discovery"] += 1
                        iss = idp.discovery_issuer_override or idp.issuer
                    self.send_json({
                        "issuer": iss,
                        "authorization_endpoint": idp.base + "/oidc/authorize",
                        "token_endpoint": idp.base + "/oidc/token",
                        "jwks_uri": idp.base + "/oidc/jwks",
                        "end_session_endpoint": idp.base + "/oidc/logout",
                    })
                elif self.path == "/oidc/jwks":
                    with idp.lock:
                        idp.counts["jwks"] += 1
                    self.send_json({"keys": [idp.oidc_key.jwk()]})
                else:
                    self.send_json({"error": "not_found"}, 404)

            def do_POST(self):
                if self.path != "/oidc/token":
                    self.send_json({"error": "not_found"}, 404)
                    return
                n = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(n).decode()
                form = urllib.parse.parse_qs(raw, keep_blank_values=True)
                with idp.lock:
                    idp.counts["token"] += 1
                    ttl = idp.token_ttl
                grant = form.get("grant_type", [""])[0]
                if grant == "authorization_code":
                    verifier = form.get("code_verifier", [""])[0]
                    digest = b64url(hashlib.sha256(verifier.encode()).digest())
                    if idp.expected_code_challenge and digest != idp.expected_code_challenge:
                        self.send_json({"error": "invalid_grant", "error_description": "pkce mismatch"}, 400)
                        return
                    self.send_json({
                        "access_token": "at-code-" + form.get("code", [""])[0],
                        "token_type": "Bearer",
                        "expires_in": ttl,
                    })
                elif grant == "client_credentials":
                    if form.get("client_id", [""])[0] != "m2m-client" or form.get("client_secret", [""])[0] != "m2m-secret":
                        self.send_json({"error": "invalid_client"}, 401)
                        return
                    with idp.lock:
                        idp.cc_seq += 1
                        seq = idp.cc_seq
                    self.send_json({"access_token": f"m2m-cc-{seq}", "token_type": "Bearer", "expires_in": ttl})
                elif grant == "urn:ietf:params:oauth:grant-type:jwt-bearer":
                    assertion = form.get("assertion", [""])[0]
                    if not assertion:
                        self.send_json({"error": "invalid_request"}, 400)
                        return
                    self.send_json({"access_token": f"jwt-tok-{len(assertion)}", "token_type": "Bearer", "expires_in": ttl})
                elif grant == "refresh_token":
                    rt = form.get("refresh_token", [""])[0]
                    with idp.lock:
                        if rt != idp.expected_refresh_token:
                            self.send_json({"error": "invalid_grant", "error_description": "stale refresh token"}, 400)
                            return
                        idp.refresh_seq += 1
                        seq = idp.refresh_seq
                        nxt = f"rt-rotated-{seq}"
                        idp.expected_refresh_token = nxt
                    self.send_json({
                        "access_token": f"at-refreshed-{seq}",
                        "refresh_token": nxt,
                        "token_type": "Bearer",
                        "expires_in": ttl,
                    })
                else:
                    self.send_json({"error": "unsupported_grant_type"}, 400)

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.httpd.daemon_threads = True
        self.base = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        self.issuer = self.base + "/oidc"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def stop(self):
        self.httpd.shutdown()


class OAuthTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.sa_key = Key("RSA", "sa-key-1")
        cls.idp = MockOAuthIdP(cls.sa_key)
        cls.env = {
            "OAUTH_ALLOW_INSECURE_HTTP": "1",
            "JOSE_ALLOW_INSECURE_HTTP": "1",
            "LLM_FETCH_ALLOW_PRIVATE_NET": "1",
            "OAUTH_ISSUER": cls.idp.issuer,
            "OAUTH_AUTH_EP": cls.idp.base + "/oidc/authorize",
            "OAUTH_TOKEN_EP": cls.idp.base + "/oidc/token",
            "OAUTH_TOKEN_SKEW_S": "0",
            "SA_KEY_FILE": cls.sa_key.path,
        }
        cls.srv = Server(dict(cls.env, APP_PORT="0"), bin_path=BIN, port_var="APP_PORT")

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()
        cls.idp.stop()

    def setUp(self):
        self.srv.get("/cache-clear", "POST")
        with self.idp.lock:
            self.idp.discovery_issuer_override = None
            self.idp.expected_code_challenge = None
            self.idp.token_ttl = 120
            self.idp.expected_refresh_token = "rt-initial"
            for k in self.idp.counts:
                self.idp.counts[k] = 0

    def test_01_oidc_discovery_caching_and_issuer_mismatch(self):
        s1, _, b1 = self.srv.get("/discover")
        s2, _, b2 = self.srv.get("/discover")
        self.assertEqual((s1, s2), (200, 200))
        doc1 = json.loads(b1)
        self.assertEqual(doc1["issuer"], self.idp.issuer)
        self.assertEqual(b1, b2)
        self.assertEqual(self.idp.counts["discovery"], 1)

        self.srv.get("/cache-clear", "POST")
        self.idp.discovery_issuer_override = "https://evil.example/oidc"
        s3, _, _ = self.srv.get("/discover")
        self.assertEqual(s3, 503)

    def test_02_pkce_authorize_url_and_code_exchange(self):
        st, _, body = self.srv.get("/pkce")
        self.assertEqual(st, 200)
        info = json.loads(body)
        verifier = info["verifier"]
        challenge = info["challenge"]
        self.assertEqual(len(verifier), 43)
        self.assertEqual(b64url(hashlib.sha256(verifier.encode()).digest()), challenge)
        parsed = urllib.parse.urlparse(info["url"])
        qs = urllib.parse.parse_qs(parsed.query)
        self.assertEqual(qs["response_type"], ["code"])
        self.assertEqual(qs["client_id"], ["web-client"])
        self.assertEqual(qs["code_challenge"], [challenge])
        self.assertEqual(qs["code_challenge_method"], ["S256"])

        self.idp.expected_code_challenge = challenge
        s_ok, _, tok_body = self.srv.get(
            "/exchange",
            "POST",
            urllib.parse.urlencode({"code": "authz-99", "code_verifier": verifier}).encode(),
        )
        self.assertEqual(s_ok, 200)
        self.assertEqual(json.loads(tok_body)["access_token"], "at-code-authz-99")

        s_bad, _, _ = self.srv.get(
            "/exchange",
            "POST",
            urllib.parse.urlencode({"code": "authz-99", "code_verifier": "wrong-verifier"}).encode(),
        )
        self.assertEqual(s_bad, 400)

    def test_03_id_token_verification_nonce_and_azp(self):
        now = int(time.time())
        good_tok = make_jwt(self.idp.oidc_key, {
            "iss": self.idp.issuer,
            "aud": "web-client",
            "sub": "user-42",
            "nonce": "nn-secret-123",
            "iat": now - 5,
            "exp": now + 300,
        })
        st, _, body = self.srv.get(
            "/verify-id",
            "POST",
            urllib.parse.urlencode({"id_token": good_tok, "nonce": "nn-secret-123"}).encode(),
        )
        self.assertEqual(st, 200)
        self.assertEqual(json.loads(body)["sub"], "user-42")

        st_bad_nonce, _, _ = self.srv.get(
            "/verify-id",
            "POST",
            urllib.parse.urlencode({"id_token": good_tok, "nonce": "nn-wrong-123"}).encode(),
        )
        self.assertEqual(st_bad_nonce, 401)

        bad_azp = make_jwt(self.idp.oidc_key, {
            "iss": self.idp.issuer,
            "aud": ["web-client", "other-app"],
            "azp": "other-app",
            "sub": "user-42",
            "nonce": "nn-secret-123",
            "iat": now - 5,
            "exp": now + 300,
        })
        st_azp, _, _ = self.srv.get(
            "/verify-id",
            "POST",
            urllib.parse.urlencode({"id_token": bad_azp, "nonce": "nn-secret-123"}).encode(),
        )
        self.assertEqual(st_azp, 401)

    def test_04_m2m_client_credentials_cached_and_refreshed(self):
        def call_one(_):
            st, _, body = self.srv.get("/m2m/cc")
            return st, body

        with concurrent.futures.ThreadPoolExecutor(16) as pool:
            results = list(pool.map(call_one, range(16)))
        self.assertTrue(all(st == 200 for st, _ in results))
        toks = {b.decode() for _, b in results}
        self.assertEqual(len(toks), 1)
        first_tok = next(iter(toks))
        self.assertEqual(self.idp.counts["token"], 1)

        # Short TTL refresh test (skew=0, ttl=1s)
        self.srv.get("/cache-clear", "POST")
        with self.idp.lock:
            self.idp.counts["token"] = 0
            self.idp.token_ttl = 1
        s1, _, b1 = self.srv.get("/m2m/cc")
        self.assertEqual(s1, 200)
        time.sleep(1.2)
        s2, _, b2 = self.srv.get("/m2m/cc")
        self.assertEqual(s2, 200)
        self.assertNotEqual(b1, b2)
        self.assertNotEqual(first_tok, b2.decode())
        self.assertEqual(self.idp.counts["token"], 2)

    def test_05_jwt_bearer_and_refresh_token_rotation(self):
        st1, _, b1 = self.srv.get("/m2m/jwt?assertion=signed.jwt.payload")
        st2, _, b2 = self.srv.get("/m2m/jwt?assertion=signed.jwt.payload")
        self.assertEqual((st1, st2), (200, 200))
        self.assertEqual(b1, b2)
        self.assertEqual(self.idp.counts["token"], 1)

        rs1, _, rb1 = self.srv.get("/m2m/jwt-rs256")
        rs2, _, rb2 = self.srv.get("/m2m/jwt-rs256")
        self.assertEqual((rs1, rs2), (200, 200))
        self.assertEqual(rb1, rb2)
        self.assertEqual(self.idp.counts["token"], 2)

        with self.idp.lock:
            self.idp.token_ttl = 1
        rf1, _, rfb1 = self.srv.get("/m2m/refresh")
        time.sleep(1.2)
        rf2, _, rfb2 = self.srv.get("/m2m/refresh")
        self.assertEqual((rf1, rf2), (200, 200))
        self.assertNotEqual(rfb1, rfb2)
        self.assertEqual(self.idp.expected_refresh_token, "rt-rotated-2")


if __name__ == "__main__":
    unittest.main(verbosity=2)
