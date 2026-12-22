#!/usr/bin/env python3
"""jose component integration tests.

Drives tests/integration/jose/approvals_api.llm (path in APPROVALS_API_BIN)
against a mock identity provider that serves an IAP-style JWK set and an
OIDC issuer (discovery document plus JWKS), with fetch counters and fault
injection. Keys and signatures come from the openssl CLI.
"""
import base64
import hashlib
import hmac
import json
import os
import sys
import threading
import time
import unittest
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(__file__))
from jose_keys import Key, b64url, make_jwt  # noqa: E402
from test_http_server import Server  # noqa: E402

BIN = os.environ.get("APPROVALS_API_BIN", "target/approvals_api")
AUD = "/projects/4417/global/backendServices/9921"


class IdP:
    """Mock Google IAP key endpoint and OIDC issuer."""

    def __init__(self):
        self.iap_keys = [Key("EC", "iap-1")]
        self.oidc_keys = [Key("RSA", "partner-rsa-1"), Key("EC", "partner-ec-1")]
        self.fetches = {"iap": 0, "oidc_jwks": 0, "discovery": 0}
        self.fail = set()  # endpoints answering 503
        self.delay = 0.0
        self.discovery_issuer_override = None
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
                name = {"/iap/jwk": "iap", "/oidc/jwks": "oidc_jwks",
                        "/oidc/.well-known/openid-configuration": "discovery"}.get(self.path)
                if not name:
                    self.send_json({"error": "not found"}, 404)
                    return
                idp.fetches[name] += 1
                time.sleep(idp.delay)
                if name in idp.fail:
                    self.send_json({"error": "unavailable"}, 503)
                elif name == "iap":
                    self.send_json({"keys": [k.jwk() for k in idp.iap_keys]})
                elif name == "oidc_jwks":
                    self.send_json({"keys": [k.jwk() for k in idp.oidc_keys]})
                else:
                    self.send_json({"issuer": idp.discovery_issuer_override or idp.issuer,
                                    "jwks_uri": idp.base + "/oidc/jwks"})

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.httpd.daemon_threads = True
        self.base = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        self.issuer = self.base + "/oidc"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def stop(self):
        self.httpd.shutdown()


def iap_claims(**over):
    now = int(time.time())
    c = {"iss": "https://cloud.google.com/iap", "aud": AUD, "sub": "accounts.google.com:1180",
         "email": "dana.ortiz@acme.example", "hd": "acme.example", "iat": now - 5, "exp": now + 600}
    c.update(over)
    return {k: v for k, v in c.items() if v is not None}


class JoseTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.idp = IdP()
        cls.sa_key = Key("RSA", "sa-key-1")
        cls.env = {
            "JOSE_IAP_JWKS_URL": cls.idp.base + "/iap/jwk",
            "JOSE_ALLOW_INSECURE_HTTP": "1",
            "LLM_FETCH_ALLOW_PRIVATE_NET": "1",
            "IAP_AUDIENCE": AUD,
            "PARTNER_ISSUER": cls.idp.issuer,
            "SA_KEY_FILE": cls.sa_key.path,
            "JOSE_JWKS_MIN_REFRESH_S": "1",
        }
        cls.srv = Server(dict(cls.env, APP_PORT="0"), bin_path=BIN, port_var="APP_PORT")

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()
        cls.idp.stop()

    def me(self, token):
        headers = {} if token is None else {"x-goog-iap-jwt-assertion": token}
        return self.srv.get("/me", headers=headers)

    def partner(self, token):
        return self.srv.get("/partner/orders", headers={"Authorization": f"Bearer {token}"})

    # ---------------------------------------------------------------- IAP positive

    def test_01_valid_iap_assertion(self):
        status, _, body = self.me(make_jwt(self.idp.iap_keys[0], iap_claims()))
        self.assertEqual(status, 200, body)
        self.assertEqual(json.loads(body), {"approver": "dana.ortiz@acme.example"})

    def test_02_keys_cached_across_requests(self):
        self.me(make_jwt(self.idp.iap_keys[0], iap_claims()))
        before = self.idp.fetches["iap"]
        for _ in range(25):
            status, _, _ = self.me(make_jwt(self.idp.iap_keys[0], iap_claims()))
            self.assertEqual(status, 200)
        self.assertEqual(self.idp.fetches["iap"], before, "JWKS refetched despite max-age")

    def test_03_clock_skew_tolerated(self):
        now = int(time.time())
        status, _, body = self.me(make_jwt(self.idp.iap_keys[0], iap_claims(exp=now - 30)))
        self.assertEqual(status, 200, body)

    # ---------------------------------------------------------------- IAP negative

    def test_10_missing_header(self):
        status, _, body = self.me(None)
        self.assertEqual((status, body), (401, b"missing token"))

    def test_11_expired(self):
        status, _, body = self.me(make_jwt(self.idp.iap_keys[0], iap_claims(exp=int(time.time()) - 600)))
        self.assertEqual((status, body), (401, b"token expired"))

    def test_12_wrong_audience(self):
        tok = make_jwt(self.idp.iap_keys[0], iap_claims(aud="/projects/4417/global/backendServices/1"))
        status, _, body = self.me(tok)
        self.assertEqual(status, 401)
        self.assertIn(b"audience", body)

    def test_13_wrong_issuer(self):
        status, _, body = self.me(make_jwt(self.idp.iap_keys[0], iap_claims(iss="https://accounts.google.com")))
        self.assertEqual(status, 401)
        self.assertIn(b"issuer", body)

    def test_14_alg_none(self):
        h = b64url(json.dumps({"alg": "none", "typ": "JWT", "kid": "iap-1"}).encode())
        p = b64url(json.dumps(iap_claims()).encode())
        status, _, body = self.me(f"{h}.{p}.")
        self.assertEqual(status, 401)
        self.assertIn(b"'none' not accepted", body)

    def test_15_hs256_key_confusion(self):
        """Classic attack: HMAC-sign with the public key as the secret."""
        h = b64url(json.dumps({"alg": "HS256", "typ": "JWT", "kid": "iap-1"}).encode())
        p = b64url(json.dumps(iap_claims()).encode())
        secret = json.dumps(self.idp.iap_keys[0].jwk()).encode()
        sig = b64url(hmac.new(secret, f"{h}.{p}".encode(), hashlib.sha256).digest())
        status, _, body = self.me(f"{h}.{p}.{sig}")
        self.assertEqual(status, 401)
        self.assertIn(b"HS256", body)

    def test_16_rs256_refused_for_iap(self):
        rsa = Key("RSA", "iap-1")
        status, _, body = self.me(make_jwt(rsa, iap_claims()))
        self.assertEqual(status, 401)
        self.assertIn(b"RS256", body)

    def test_17_tampered_payload(self):
        tok = make_jwt(self.idp.iap_keys[0], iap_claims())
        h, _, s = tok.split(".")
        forged = b64url(json.dumps(iap_claims(email="cfo@acme.example")).encode())
        status, _, body = self.me(f"{h}.{forged}.{s}")
        self.assertEqual((status, body), (401, b"signature verification failed"))

    def test_18_attacker_key_with_real_kid(self):
        evil = Key("EC", "iap-1")
        status, _, body = self.me(make_jwt(evil, iap_claims()))
        self.assertEqual((status, body), (401, b"signature verification failed"))

    def test_19_missing_kid(self):
        tok = make_jwt(self.idp.iap_keys[0], iap_claims(), header={"alg": "ES256", "typ": "JWT"})
        self.assertEqual(self.me(tok)[2], b"token has no kid")

    def test_20_not_yet_valid(self):
        now = int(time.time())
        status, _, body = self.me(make_jwt(self.idp.iap_keys[0], iap_claims(nbf=now + 900, exp=now + 1800)))
        self.assertEqual((status, body), (401, b"token not yet valid"))

    def test_21_no_email(self):
        status, _, body = self.me(make_jwt(self.idp.iap_keys[0], iap_claims(email=None)))
        self.assertEqual((status, body), (401, b"IAP token has no email"))

    def test_22_garbage_and_oversized(self):
        self.assertEqual(self.me("not-a-jwt")[0], 401)
        self.assertEqual(self.me("a.b.c")[0], 401)
        status, _, body = self.me("x" * 20000)
        self.assertIn(status, (401, 431))

    def test_23_unknown_kid_refetch_is_rate_limited(self):
        self.me(make_jwt(self.idp.iap_keys[0], iap_claims()))  # warm
        stranger = Key("EC", "iap-unknown")
        before = self.idp.fetches["iap"]
        status, _, body = self.me(make_jwt(stranger, iap_claims()))
        self.assertEqual(status, 401)
        self.assertIn(b"unknown signing key id", body)
        for _ in range(5):
            self.me(make_jwt(stranger, iap_claims()))
        self.assertLessEqual(self.idp.fetches["iap"] - before, 1, "unknown kids hammer the JWKS endpoint")

    # ---------------------------------------------------------------- OIDC

    def partner_claims(self, **over):
        now = int(time.time())
        c = {"iss": self.idp.issuer, "aud": ["orders-api", "billing-api"], "sub": "partner:globex",
             "iat": now, "exp": now + 300}
        c.update(over)
        return c

    def test_30_oidc_rs256(self):
        status, _, body = self.partner(make_jwt(self.idp.oidc_keys[0], self.partner_claims()))
        self.assertEqual(status, 200, body)
        self.assertEqual(json.loads(body)["partner"], "partner:globex")

    def test_31_oidc_es256(self):
        status, _, body = self.partner(make_jwt(self.idp.oidc_keys[1], self.partner_claims()))
        self.assertEqual(status, 200, body)

    def test_32_oidc_audience_not_listed(self):
        tok = make_jwt(self.idp.oidc_keys[0], self.partner_claims(aud=["billing-api"]))
        self.assertEqual(self.partner(tok)[0], 401)

    def test_33_oidc_alg_mismatch_with_key(self):
        """ES256 header pointing at the RSA key id must be refused."""
        ec = Key("EC", "partner-rsa-1")
        status, _, body = self.partner(make_jwt(ec, self.partner_claims()))
        self.assertEqual(status, 401)
        self.assertIn(b"not usable", body)

    def test_34_weak_rsa_key_refused(self):
        weak = Key("RSA", "partner-weak", bits=1024)
        self.idp.oidc_keys.append(weak)
        try:
            time.sleep(1.1)  # past the refetch rate limit, so the new key is seen
            status, _, body = self.partner(make_jwt(weak, self.partner_claims()))
            self.assertEqual(status, 401)
            self.assertIn(b"not usable", body)
        finally:
            self.idp.oidc_keys.remove(weak)

    def test_35_key_rotation(self):
        self.partner(make_jwt(self.idp.oidc_keys[0], self.partner_claims()))
        new = Key("RSA", "partner-rsa-2")
        self.idp.oidc_keys.append(new)
        try:
            time.sleep(1.1)  # past JOSE_JWKS_MIN_REFRESH_S=1 for this server
            status, _, body = self.partner(make_jwt(new, self.partner_claims()))
            self.assertEqual(status, 200, body)
        finally:
            self.idp.oidc_keys.remove(new)

    # ---------------------------------------------------------------- service-account assertions

    def test_40_sign_rs256_assertion(self):
        status, headers, body = self.srv.get("/assertion")
        self.assertEqual(status, 200, body)
        h, p, s = body.decode().split(".")
        pad = lambda x: x + "=" * (-len(x) % 4)
        header = json.loads(base64.urlsafe_b64decode(pad(h)))
        claims = json.loads(base64.urlsafe_b64decode(pad(p)))
        self.assertEqual(header, {"alg": "RS256", "typ": "JWT", "kid": "sa-key-1"})
        self.assertEqual(claims["iss"], "uploader@acme-prod.iam.gserviceaccount.com")
        sig = base64.urlsafe_b64decode(pad(s))
        self.assertTrue(self.sa_key.verify(f"{h}.{p}".encode(), sig), "signature does not verify with openssl")


class ColdStartTests(unittest.TestCase):
    """Separate server processes so the JWKS cache starts empty."""

    def setUp(self):
        self.idp = IdP()

    def tearDown(self):
        self.idp.stop()

    def start(self, **env):
        base = {"JOSE_IAP_JWKS_URL": self.idp.base + "/iap/jwk", "JOSE_ALLOW_INSECURE_HTTP": "1",
                "LLM_FETCH_ALLOW_PRIVATE_NET": "1",
                "IAP_AUDIENCE": AUD, "PARTNER_ISSUER": self.idp.issuer, "APP_PORT": "0"}
        base.update(env)
        return Server(base, bin_path=BIN, port_var="APP_PORT")

    def test_concurrent_cold_requests_share_one_fetch(self):
        self.idp.delay = 0.5
        srv = self.start()
        try:
            tok = make_jwt(self.idp.iap_keys[0], iap_claims())
            results = []
            threads = [threading.Thread(target=lambda: results.append(
                srv.get("/me", headers={"x-goog-iap-jwt-assertion": tok})[0])) for _ in range(40)]
            for t in threads:
                t.start()
            for t in threads:
                t.join()
            self.assertEqual(results, [200] * 40)
            self.assertEqual(self.idp.fetches["iap"], 1, "single-flight refresh failed")
        finally:
            srv.stop()

    def test_key_endpoint_down_then_recovers(self):
        self.idp.fail.add("iap")
        srv = self.start(JOSE_JWKS_MIN_REFRESH_S="0")
        try:
            tok = make_jwt(self.idp.iap_keys[0], iap_claims())
            status, _, body = srv.get("/me", headers={"x-goog-iap-jwt-assertion": tok})
            self.assertEqual(status, 503)
            self.assertIn(b"HTTP 503", body)
            self.idp.fail.clear()
            status, _, _ = srv.get("/me", headers={"x-goog-iap-jwt-assertion": tok})
            self.assertEqual(status, 200)
        finally:
            srv.stop()

    def test_discovery_issuer_mismatch(self):
        self.idp.discovery_issuer_override = "https://evil.example/oidc"
        srv = self.start()
        try:
            tok = make_jwt(self.idp.oidc_keys[0], {"iss": self.idp.issuer, "aud": "orders-api", "sub": "p",
                                                   "exp": int(time.time()) + 60})
            status, _, body = srv.get("/partner/orders", headers={"Authorization": f"Bearer {tok}"})
            self.assertEqual(status, 503)
            self.assertIn(b"does not match", body)
        finally:
            srv.stop()

    def test_plain_http_key_source_refused_by_default(self):
        srv = self.start(JOSE_ALLOW_INSECURE_HTTP="0")
        try:
            tok = make_jwt(self.idp.iap_keys[0], iap_claims())
            status, _, body = srv.get("/me", headers={"x-goog-iap-jwt-assertion": tok})
            self.assertEqual(status, 503)
            self.assertIn(b"must use https", body)
            self.assertEqual(self.idp.fetches["iap"], 0)
        finally:
            srv.stop()


if __name__ == "__main__":
    unittest.main(verbosity=2)
