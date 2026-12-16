"""Test keys and JWT signing for the jose and store-gcs suites.

Uses the openssl CLI (the Python here has no `cryptography` module). Keys
are generated once per run into a temp directory.
"""
import base64
import json
import os
import subprocess
import tempfile


def b64url(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def b64url_int(n, length=None):
    raw = n.to_bytes(length or (n.bit_length() + 7) // 8, "big")
    return b64url(raw)


# These keys belong to simulated external parties (identity providers, a
# service account issuer), which are outside the process under test. Under a
# FIPS-only OPENSSL_CONF for the server, the fixtures must still be able to
# mint deliberately weak keys (1024-bit RSA) for the negative tests.
FIXTURE_ENV = {k: v for k, v in os.environ.items() if k != "OPENSSL_CONF"}


def run(*args, data=None):
    return subprocess.run(args, input=data, capture_output=True, check=True, env=FIXTURE_ENV).stdout


class Key:
    def __init__(self, kind, kid, bits=2048, directory=None):
        self.kind, self.kid = kind, kid
        self.dir = directory or tempfile.mkdtemp(prefix="jose-keys-")
        self.path = os.path.join(self.dir, f"{kid}.pem")
        if kind == "EC":
            run("openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", self.path)
        else:
            run("openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt", f"rsa_keygen_bits:{bits}", "-out", self.path)
        self.pub_path = self.path + ".pub"
        run("openssl", "pkey", "-in", self.path, "-pubout", "-out", self.pub_path)
        self.alg = "ES256" if kind == "EC" else "RS256"

    def pem(self):
        with open(self.path, "rb") as f:
            return f.read()

    def jwk(self):
        if self.kind == "EC":
            der = run("openssl", "pkey", "-in", self.path, "-pubout", "-outform", "DER")
            point = der[-65:]
            assert point[0] == 4
            return {"kty": "EC", "crv": "P-256", "kid": self.kid, "alg": "ES256", "use": "sig",
                    "x": b64url(point[1:33]), "y": b64url(point[33:])}
        mod = run("openssl", "rsa", "-in", self.path, "-noout", "-modulus").decode().strip().split("=", 1)[1]
        return {"kty": "RSA", "kid": self.kid, "alg": "RS256", "use": "sig",
                "n": b64url(bytes.fromhex(mod)), "e": "AQAB"}

    def sign_raw(self, signing_input):
        sig = run("openssl", "dgst", "-sha256", "-sign", self.path, data=signing_input)
        if self.kind == "EC":
            return der_to_raw_ecdsa(sig)
        return sig

    def verify(self, signing_input, sig):
        if self.kind == "EC":
            sig = raw_to_der_ecdsa(sig)
        with tempfile.NamedTemporaryFile(delete=False) as f:
            f.write(sig)
        try:
            r = subprocess.run(["openssl", "dgst", "-sha256", "-verify", self.pub_path, "-signature", f.name],
                               input=signing_input, capture_output=True)
            return r.returncode == 0
        finally:
            os.unlink(f.name)


def der_to_raw_ecdsa(der):
    # SEQUENCE { INTEGER r, INTEGER s }
    assert der[0] == 0x30
    i = 2 if der[1] < 0x80 else 3
    out = b""
    for _ in range(2):
        assert der[i] == 0x02
        ln = der[i + 1]
        v = der[i + 2:i + 2 + ln].lstrip(b"\x00")
        out += v.rjust(32, b"\x00")
        i += 2 + ln
    return out


def raw_to_der_ecdsa(raw):
    def integer(b):
        b = b.lstrip(b"\x00") or b"\x00"
        if b[0] & 0x80:
            b = b"\x00" + b
        return b"\x02" + bytes([len(b)]) + b
    body = integer(raw[:32]) + integer(raw[32:])
    return b"\x30" + bytes([len(body)]) + body


def make_jwt(key, claims, header=None, alg=None):
    h = {"alg": alg or key.alg, "typ": "JWT", "kid": key.kid}
    if header is not None:
        h = header
    signing_input = (b64url(json.dumps(h).encode()) + "." + b64url(json.dumps(claims).encode())).encode()
    return signing_input.decode() + "." + b64url(key.sign_raw(signing_input))
