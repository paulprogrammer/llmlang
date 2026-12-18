#!/usr/bin/env python3
"""pg component integration tests against a real PostgreSQL 17.

Drives tests/integration/pg/ap_ledger.llm (AP_LEDGER_BIN). A disposable
PostgreSQL 17 instance (local Homebrew postgres on macOS; postgres:17-alpine
container via podman/docker elsewhere) runs with TLS on, using a CA generated
per run; the app connects with sslmode=verify-full.
"""
import concurrent.futures
import json
import os
import pwd
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.dirname(__file__))
from test_http_server import Server, free_port  # noqa: E402

BIN = os.environ.get("AP_LEDGER_BIN", "target/ap_ledger")
CLI = os.environ.get("PG_CONTAINER_CLI") or ("podman" if shutil.which("podman") else "docker")
IMAGE = os.environ.get("PG_IMAGE", "docker.io/library/postgres:17-alpine")
PASSWORD = "s3cret/with@odd:chars"

SCHEMA = """
CREATE TABLE vendors (id int PRIMARY KEY, name text NOT NULL CHECK (name <> ''));
CREATE TABLE budgets (vendor_id int PRIMARY KEY REFERENCES vendors(id),
                      remaining_cents bigint NOT NULL CHECK (remaining_cents >= 0));
CREATE TABLE invoices (number text PRIMARY KEY,
                       vendor_id int NOT NULL REFERENCES vendors(id),
                       amount_cents bigint NOT NULL CHECK (amount_cents > 0),
                       total numeric(14,2) GENERATED ALWAYS AS (amount_cents / 100.0) STORED,
                       note text,
                       approved boolean NOT NULL DEFAULT false,
                       approved_by text,
                       scan bytea);
CREATE TABLE audit (id bigserial PRIMARY KEY,
                    invoice_number text NOT NULL REFERENCES invoices(number),
                    actor text NOT NULL CHECK (actor <> ''),
                    action text NOT NULL,
                    at timestamptz NOT NULL DEFAULT now());
CREATE TABLE remittances (vendor_id int NOT NULL REFERENCES vendors(id),
                          number text NOT NULL REFERENCES invoices(number),
                          paid_cents bigint NOT NULL CHECK (paid_cents > 0),
                          ref text NOT NULL,
                          PRIMARY KEY (number, ref));
"""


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


def openssl(*args, cwd):
    subprocess.run([_openssl_bin(), *args], cwd=cwd, check=True, capture_output=True)


def _find_local_pg_dir():
    """Locate local PostgreSQL binaries (Homebrew, Alpine, or Debian/Ubuntu)."""
    tools = ("initdb", "postgres", "pg_isready", "psql")
    if all(shutil.which(t) for t in tools):
        return os.path.dirname(shutil.which("initdb"))
    candidates = [
        "/opt/homebrew/opt/postgresql@17/bin",
        "/opt/homebrew/opt/postgresql@18/bin",
        "/opt/homebrew/opt/postgresql@16/bin",
        "/opt/homebrew/opt/postgresql/bin",
        "/usr/local/opt/postgresql@17/bin",
        "/usr/local/opt/postgresql@18/bin",
        "/usr/local/opt/postgresql@16/bin",
        "/usr/local/opt/postgresql/bin",
        "/usr/libexec/postgresql17",
        "/usr/libexec/postgresql18",
        "/usr/libexec/postgresql16",
        "/usr/lib/postgresql/17/bin",
        "/usr/lib/postgresql/16/bin",
    ]
    for d in candidates:
        if all(os.path.isfile(os.path.join(d, t)) for t in tools):
            return d
    return None


def _use_local_pg():
    if sys.platform == "darwin" or os.environ.get("PG_USE_LOCAL") == "1":
        return True
    return not shutil.which(CLI) and _find_local_pg_dir() is not None


def make_ca(d, name):
    # CA extensions are explicit: req -x509 otherwise takes them from the
    # active openssl.cnf, and a FIPS-only config has no [req] section.
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", f"/CN={name}",
            "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign,cRLSign",
            "-keyout", f"{name}.key", "-out", f"{name}.crt", cwd=d)


class Postgres:
    def __init__(self):
        self.dir = tempfile.mkdtemp(prefix="llm-pg-certs-")
        self.local_bin = None
        self.local_data = None
        self.proc = None
        self.name = None
        try:
            make_ca(self.dir, "ap-test-ca")
            make_ca(self.dir, "rogue-ca")
            with open(os.path.join(self.dir, "san.cnf"), "w") as f:
                f.write("subjectAltName=DNS:localhost,IP:127.0.0.1\n")
            openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost", "-keyout", "server.key",
                    "-out", "server.csr", cwd=self.dir)
            openssl("x509", "-req", "-in", "server.csr", "-CA", "ap-test-ca.crt", "-CAkey", "ap-test-ca.key",
                    "-CAcreateserial", "-days", "2", "-extfile", "san.cnf", "-out", "server.crt", cwd=self.dir)
            os.chmod(self.dir, 0o755)
            for f in os.listdir(self.dir):
                os.chmod(os.path.join(self.dir, f), 0o644)
            if _use_local_pg():
                self._start_local()
            else:
                self._start_container()
            self.psql(SCHEMA)
        except Exception:
            self.stop()
            raise

    def _pg_cmd(self, name):
        return os.path.join(self.local_bin, name)

    def _start_local(self):
        self.local_bin = _find_local_pg_dir()
        if not self.local_bin:
            raise RuntimeError("local PostgreSQL binaries not found (brew install postgresql@17)")
        self.local_data = os.path.join(self.dir, "pgdata")
        pwfile = os.path.join(self.dir, "pgpass")
        with open(pwfile, "w") as f:
            f.write(PASSWORD + "\n")
        os.chmod(pwfile, 0o600)
        os.chmod(os.path.join(self.dir, "server.key"), 0o600)
        run_as = {}
        if hasattr(os, "geteuid") and os.geteuid() == 0:
            pw = pwd.getpwnam("postgres")
            os.chown(self.dir, pw.pw_uid, pw.pw_gid)
            for fname in ("pgpass", "server.key", "server.crt"):
                os.chown(os.path.join(self.dir, fname), pw.pw_uid, pw.pw_gid)
            run_as = {"user": pw.pw_uid, "group": pw.pw_gid}
        r = subprocess.run(
            [self._pg_cmd("initdb"), "-D", self.local_data, "-U", "ap",
             "--pwfile", pwfile, "--auth=scram-sha-256", "--encoding=UTF8", "--no-locale"],
            capture_output=True, text=True, **run_as,
        )
        if r.returncode != 0:
            raise RuntimeError(f"local initdb failed ({r.returncode}):\n{r.stdout}\n{r.stderr}")
        os.unlink(pwfile)
        self.port = free_port()
        log_path = os.path.join(self.dir, "pg.log")
        with open(log_path, "wb") as log_f:
            self.proc = subprocess.Popen(
                [self._pg_cmd("postgres"), "-D", self.local_data,
                 "-h", "127.0.0.1", "-p", str(self.port),
                 "-c", "unix_socket_directories=",
                 "-c", "ssl=on",
                 "-c", f"ssl_cert_file={os.path.join(self.dir, 'server.crt')}",
                 "-c", f"ssl_key_file={os.path.join(self.dir, 'server.key')}",
                 "-c", "max_connections=60"],
                stdin=subprocess.DEVNULL, stdout=log_f, stderr=subprocess.STDOUT, **run_as,
            )
        deadline = time.time() + 60
        while True:
            if self.proc.poll() is not None:
                log = open(log_path).read() if os.path.isfile(log_path) else ""
                raise RuntimeError(f"local postgres exited early ({self.proc.returncode}):\n{log}")
            r = subprocess.run(
                [self._pg_cmd("pg_isready"), "-h", "127.0.0.1", "-p", str(self.port), "-U", "ap", "-d", "postgres"],
                capture_output=True,
            )
            if r.returncode == 0:
                break
            if time.time() > deadline:
                log = open(log_path).read() if os.path.isfile(log_path) else ""
                raise RuntimeError(f"local postgres did not become ready:\n{log}")
            time.sleep(0.2)
        self.psql("CREATE DATABASE ledger;", database="postgres")

    def _start_container(self):
        self.name = f"llm-pg-test-{os.getpid()}"
        start = ("cp /certs/server.crt /certs/server.key /var/lib/postgresql/ && "
                 "chown postgres /var/lib/postgresql/server.* && chmod 600 /var/lib/postgresql/server.key && "
                 "exec docker-entrypoint.sh postgres -c ssl=on "
                 "-c ssl_cert_file=/var/lib/postgresql/server.crt -c ssl_key_file=/var/lib/postgresql/server.key "
                 "-c max_connections=60")
        subprocess.run([CLI, "run", "-d", "--rm", "--name", self.name, "-e", f"POSTGRES_PASSWORD={PASSWORD}",
                        "-e", "POSTGRES_USER=ap", "-e", "POSTGRES_DB=ledger", "-p", "127.0.0.1::5432",
                        "-v", f"{self.dir}:/certs:ro,Z", "--entrypoint", "sh", IMAGE, "-c", start],
                       check=True, capture_output=True)
        out = subprocess.run([CLI, "port", self.name, "5432/tcp"], check=True, capture_output=True, text=True)
        self.port = int(out.stdout.strip().splitlines()[0].rsplit(":", 1)[1])
        deadline = time.time() + 60
        while True:
            r = subprocess.run([CLI, "exec", self.name, "pg_isready", "-h", "127.0.0.1", "-U", "ap", "-d", "ledger"],
                               capture_output=True)
            if r.returncode == 0:
                break
            if time.time() > deadline:
                raise RuntimeError("postgres did not become ready")
            time.sleep(0.3)

    def url(self, password=PASSWORD, ca="ap-test-ca.crt", host="localhost", port=None, extra=""):
        from urllib.parse import quote
        return (f"postgresql://ap:{quote(password, safe='')}@{host}:{port or self.port}/ledger"
                f"?sslmode=verify-full&sslrootcert={self.dir}/{ca}{extra}")

    def psql(self, sql, database="ledger"):
        if self.local_data:
            env = dict(os.environ, PGPASSWORD=PASSWORD, PGSSLMODE="require")
            r = subprocess.run(
                [self._pg_cmd("psql"), "-h", "127.0.0.1", "-p", str(self.port),
                 "-U", "ap", "-d", database, "-v", "ON_ERROR_STOP=1", "-At", "-q"],
                input=sql, capture_output=True, text=True, env=env,
            )
        else:
            r = subprocess.run([CLI, "exec", "-i", self.name, "psql", "-U", "ap", "-d", database,
                                "-v", "ON_ERROR_STOP=1", "-At", "-q"], input=sql, capture_output=True, text=True)
        if r.returncode:
            raise RuntimeError(r.stderr)
        return r.stdout.strip()

    def stop(self):
        if self.proc is not None:
            if self.proc.poll() is None:
                self.proc.send_signal(signal.SIGINT)
                try:
                    self.proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait()
            self.proc = None
        elif self.name:
            subprocess.run([CLI, "rm", "-f", self.name], capture_output=True)
            self.name = None
        shutil.rmtree(self.dir, ignore_errors=True)


def container_available():
    if _use_local_pg():
        return _find_local_pg_dir() is not None
    if not shutil.which(CLI):
        return False
    r = subprocess.run([CLI, "image", "inspect", IMAGE], capture_output=True)
    return r.returncode == 0 or subprocess.run([CLI, "pull", IMAGE], capture_output=True).returncode == 0


def unavailable_reason():
    if _use_local_pg():
        return "local PostgreSQL (brew install postgresql@17) not available"
    return f"{CLI} with {IMAGE} not available"


PG = None


def setUpModule():
    global PG
    if not container_available():
        raise unittest.SkipTest(unavailable_reason())
    PG = Postgres()


def tearDownModule():
    if PG:
        PG.stop()


class LedgerBase(unittest.TestCase):
    env = {}

    @classmethod
    def setUpClass(cls):
        env = {"APP_PORT": "0", "PG_URL": PG.url(), "PG_POOL_SIZE": "4", "PG_ACQUIRE_TIMEOUT_MS": "3000"}
        env.update(cls.env)
        cls.srv = Server(env, bin_path=BIN, port_var="APP_PORT")

    @classmethod
    def tearDownClass(cls):
        cls.srv.stop()

    def setUp(self):
        PG.psql("TRUNCATE remittances, audit, invoices, budgets, vendors RESTART IDENTITY CASCADE;"
                "INSERT INTO vendors VALUES (42, 'Acme Industrial Supply'), (77, 'Globex Freight');"
                "INSERT INTO budgets VALUES (42, 1000000);")

    def req(self, path, method="GET", body=b"", headers=None):
        return self.srv.get(path, method, body, headers or {})

    def invoice(self, number, vendor=42, cents=612345, note="net 30"):
        return self.req("/invoices", "POST", b"", {"X-Invoice": number, "X-Vendor": str(vendor),
                                                   "X-Cents": str(cents), "X-Note": note.encode()})


class LedgerTests(LedgerBase):
    def test_vendor_onboarding_and_duplicate(self):
        self.assertEqual(self.req("/vendors/501", "PUT", b"", {"X-Name": "Initech"})[0], 201)
        status, _, body = self.req("/vendors/501", "PUT", b"", {"X-Name": "Initech again"})
        self.assertEqual(status, 409)
        self.assertIn(b"23505", body)
        self.assertEqual(PG.psql("SELECT name FROM vendors WHERE id = 501"), "Initech")

    def test_invoice_roundtrip_with_large_amount_and_numeric_total(self):
        # 612345 cents is above the runtime's pointer floor (RLIMIT_NOFILE
        # hard limit): it must bind as an integer, not be dereferenced.
        self.assertEqual(self.invoice("INV-1001")[0], 201)
        status, _, body = self.req("/invoices/INV-1001")
        self.assertEqual(status, 200, body)
        self.assertEqual(body.decode(), "INV-1001|42|612345|6123.45|net 30|0")

    def test_empty_note_stored_as_null(self):
        self.invoice("INV-1002", note="")
        self.assertEqual(PG.psql("SELECT note IS NULL FROM invoices WHERE number = 'INV-1002'"), "t")
        self.assertTrue(self.req("/invoices/INV-1002")[2].decode().endswith("|<null>|0"))

    def test_hostile_and_unicode_text_is_data(self):
        note = "Robert'); DROP TABLE invoices;-- Zürich ☕ ? $1"
        self.assertEqual(self.invoice("INV-1003", note=note)[0], 201)
        self.assertEqual(PG.psql("SELECT note FROM invoices WHERE number = 'INV-1003'"), note)
        self.assertEqual(PG.psql("SELECT count(*) FROM invoices"), "1")

    def test_unknown_vendor_is_foreign_key_conflict(self):
        status, _, body = self.invoice("INV-2001", vendor=999)
        self.assertEqual(status, 409)
        self.assertIn(b"23503", body)

    def test_non_positive_amount_violates_check(self):
        status, _, body = self.invoice("INV-2002", cents=0)
        self.assertEqual(status, 409)
        self.assertIn(b"23514", body)

    def test_malformed_amount_rejected_before_sql(self):
        status, _, body = self.invoice("INV-2003", cents="12.50")
        self.assertEqual(status, 400)
        self.assertIn(b"not a decimal integer", body)
        self.assertEqual(PG.psql("SELECT count(*) FROM invoices"), "0")

    def test_missing_invoice(self):
        self.assertEqual(self.req("/invoices/INV-NOPE")[0], 404)

    def test_approval_commits_all_three_writes(self):
        self.invoice("INV-3001")
        status, _, body = self.req("/invoices/INV-3001/approve", "POST", b"", {"X-Approver": "dana.controller"})
        self.assertEqual(status, 200, body)
        self.assertEqual(PG.psql("SELECT remaining_cents FROM budgets WHERE vendor_id = 42"), "387655")
        self.assertEqual(PG.psql("SELECT approved, approved_by FROM invoices WHERE number = 'INV-3001'"),
                         "t|dana.controller")
        self.assertEqual(PG.psql("SELECT actor FROM audit WHERE invoice_number = 'INV-3001'"), "dana.controller")

    def test_approval_over_budget_rolls_back_everything(self):
        self.invoice("INV-3002", cents=1500000)
        status, _, body = self.req("/invoices/INV-3002/approve", "POST", b"", {"X-Approver": "dana.controller"})
        self.assertEqual(status, 409)
        self.assertIn(b"23514", body)
        self.assertEqual(PG.psql("SELECT approved FROM invoices WHERE number = 'INV-3002'"), "f")
        self.assertEqual(PG.psql("SELECT remaining_cents FROM budgets WHERE vendor_id = 42"), "1000000")
        self.assertEqual(PG.psql("SELECT count(*) FROM audit"), "0")

    def test_failure_in_last_statement_rolls_back_earlier_ones(self):
        self.invoice("INV-3003")
        status, _, body = self.req("/invoices/INV-3003/approve", "POST", b"", {"X-Approver": ""})
        self.assertEqual(status, 409)
        self.assertEqual(PG.psql("SELECT approved FROM invoices WHERE number = 'INV-3003'"), "f")
        self.assertEqual(PG.psql("SELECT remaining_cents FROM budgets WHERE vendor_id = 42"), "1000000")

    def test_double_approval_and_vendor_without_budget(self):
        self.invoice("INV-3004", cents=100)
        self.assertEqual(self.req("/invoices/INV-3004/approve", "POST", b"", {"X-Approver": "a"})[0], 200)
        status, _, body = self.req("/invoices/INV-3004/approve", "POST", b"", {"X-Approver": "b"})
        self.assertEqual((status, body), (409, b"invoice not found or already approved"))
        self.invoice("INV-3005", vendor=77, cents=100)
        status, _, body = self.req("/invoices/INV-3005/approve", "POST", b"", {"X-Approver": "a"})
        self.assertEqual((status, body), (409, b"vendor has no budget"))
        self.assertEqual(PG.psql("SELECT approved FROM invoices WHERE number = 'INV-3005'"), "f")

    def test_concurrent_approvals_cannot_overspend(self):
        for i in range(10):
            self.invoice(f"INV-4{i:03d}", cents=150000)
        with concurrent.futures.ThreadPoolExecutor(10) as ex:
            results = list(ex.map(lambda i: self.req(f"/invoices/INV-4{i:03d}/approve", "POST", b"",
                                                     {"X-Approver": "batch"})[0], range(10)))
        self.assertEqual(results.count(200), 6, results)  # 6 x 150000 fits in 1000000
        self.assertTrue(all(s in (200, 409, 503) for s in results), results)
        self.assertEqual(PG.psql("SELECT remaining_cents FROM budgets WHERE vendor_id = 42"), "100000")
        self.assertEqual(PG.psql("SELECT count(*) FROM invoices WHERE approved"), "6")
        self.assertEqual(PG.psql("SELECT count(*) FROM audit"), "6")

    def test_scan_bytea_roundtrip_binary_safe(self):
        self.invoice("INV-5001")
        scan = b"%PDF-1.7\n" + bytes(range(256)) * 400 + b"\x00\x00tail"
        self.assertEqual(self.req("/invoices/INV-5001/scan", "PUT", scan)[0], 204)
        self.assertEqual(PG.psql("SELECT octet_length(scan) FROM invoices WHERE number = 'INV-5001'"), str(len(scan)))
        status, headers, body = self.req("/invoices/INV-5001/scan")
        self.assertEqual(status, 200)
        self.assertEqual(body, scan)

    def test_scan_for_missing_invoice(self):
        self.assertEqual(self.req("/invoices/INV-NONE/scan", "PUT", b"%PDF")[0], 404)
        self.invoice("INV-5002")
        self.assertEqual(self.req("/invoices/INV-5002/scan")[0], 404)

    def test_totals_beyond_32_bits(self):
        for i in range(3):
            self.invoice(f"INV-6{i}", cents=999999999)
        self.assertEqual(self.req("/vendors/42/totals")[2], b"3 2999999997")
        self.assertEqual(self.req("/vendors/77/totals")[2], b"0 0")

    def test_sql_errors_are_client_errors(self):
        status, _, body = self.req("/raw", "POST", b"", {"X-SQL": "SELEC 1"})
        self.assertEqual(status, 400)
        self.assertIn(b"42601", body)
        status, _, body = self.req("/raw", "POST", b"", {"X-SQL": "DELETE FROM payroll"})
        self.assertEqual(status, 400)
        self.assertIn(b"42P01", body)

    def test_transaction_control_outside_handle_is_refused(self):
        status, _, body = self.req("/raw", "POST", b"", {"X-SQL": "BEGIN"})
        self.assertEqual(status, 400)
        self.assertIn(b"use I pg begin", body)
        time.sleep(0.2)
        self.assertEqual(PG.psql("SELECT count(*) FROM pg_stat_activity WHERE application_name = 'llmlang' "
                                 "AND state LIKE 'idle in transaction%'"), "0")
        self.assertEqual(self.req("/vendors/42/totals")[0], 200)

    def test_connections_use_tls(self):
        self.req("/vendors/42/totals")
        self.assertEqual(PG.psql("SELECT bool_and(s.ssl) FROM pg_stat_ssl s JOIN pg_stat_activity a USING (pid) "
                                 "WHERE a.application_name = 'llmlang'"), "t")

    def test_pool_reuses_connections(self):
        for _ in range(20):
            self.assertEqual(self.req("/vendors/42/totals")[0], 200)
        import json
        stats = json.loads(self.req("/pool")[2])
        self.assertLessEqual(stats["created"], 4)
        self.assertEqual(stats["in_use"], 0)

    def test_terminated_backends_are_replaced_transparently(self):
        for _ in range(4):
            self.req("/vendors/42/totals")
        PG.psql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'llmlang'")
        time.sleep(0.3)
        for _ in range(6):
            status, _, body = self.req("/vendors/42/totals")
            self.assertEqual(status, 200, body)


class NamedParamsJsonTests(LedgerBase):
    """Named :params on Postgres (with an unreferenced $1) and typed jp."""

    def test_large_invoices_as_typed_json(self):
        self.assertEqual(self.invoice("INV-2001", cents=612345, note='net 30, "rush"')[0], 201)
        self.assertEqual(self.invoice("INV-2002", cents=5000)[0], 201)
        self.assertEqual(self.invoice("INV-2003", vendor=77, cents=900000)[0], 201)
        self.assertEqual(self.req("/invoices/INV-2001/approve", "POST", b"", {"X-Approver": "j.ortiz"})[0], 200)
        status, headers, body = self.req("/vendors/42/large/100000")
        self.assertEqual(status, 200, body)
        self.assertEqual(json.loads(body), {"number": ["INV-2001"], "amount_cents": [612345],
                                            "approved": [True], "note": ['net 30, "rush"']})

    def test_threshold_is_inclusive_and_rows_are_ordered(self):
        for n, c in (("INV-2101", 100000), ("INV-2102", 250000), ("INV-2100", 99999)):
            self.assertEqual(self.invoice(n, cents=c)[0], 201)
        status, _, body = self.req("/vendors/42/large/100000")
        self.assertEqual(status, 200, body)
        doc = json.loads(body)
        self.assertEqual(doc["number"], ["INV-2101", "INV-2102"])
        self.assertEqual(doc["approved"], [False, False])

    def test_no_matching_invoices(self):
        self.assertEqual(self.invoice("INV-2201", cents=5000)[0], 201)
        status, _, body = self.req("/vendors/42/large/100000")
        self.assertEqual(status, 200, body)
        # An empty result is an instance with no rows: empty typed arrays.
        self.assertEqual(json.loads(body), {"number": [], "amount_cents": [], "approved": [], "note": []})

    def test_bad_threshold_is_rejected(self):
        status, _, body = self.req("/vendors/42/large/lots")
        self.assertEqual(status, 400, body)


class RowHelperTests(LedgerBase):
    """db insert, db get and jn (SPEC-db-helpers.md) on Postgres: remittance
    advice joined to the vendor's invoices and inserted in one transaction."""

    def setUp(self):
        super().setUp()
        for n, v, c in (("INV-3001", 42, 120000), ("INV-3002", 42, 45050), ("INV-3003", 77, 990000)):
            self.assertEqual(self.invoice(n, vendor=v, cents=c)[0], 201)

    def remit(self, vendor, lines):
        body = json.dumps({"number": [l[0] for l in lines], "paid_cents": [l[1] for l in lines],
                           "ref": [l[2] for l in lines]}).encode()
        return self.req(f"/vendors/{vendor}/remittances", "POST", body, {"Content-Type": "application/json"})

    def remitted(self, vendor, ref):
        status, _, body = self.req(f"/vendors/{vendor}/remittances/{ref}")
        self.assertEqual(status, 200, body)
        return json.loads(body)

    def test_batch_is_joined_inserted_and_fetched(self):
        status, _, body = self.remit(42, [("INV-3002", 45050, "WIRE-881"), ("INV-3001", 60000, "WIRE-881")])
        self.assertEqual(status, 201, body)
        # Joined rows in the advice's order, typed JSON, vendor_id from the invoice side.
        self.assertEqual(json.loads(body), {"vendor_id": [42, 42], "number": ["INV-3002", "INV-3001"],
                                            "paid_cents": [45050, 60000], "ref": ["WIRE-881", "WIRE-881"]})
        self.assertEqual(PG.psql("SELECT count(*), sum(paid_cents) FROM remittances WHERE ref = 'WIRE-881'"), "2|105050")
        got = self.remitted(42, "WIRE-881")
        self.assertEqual(sorted(zip(got["number"], got["paid_cents"])), [("INV-3001", 60000), ("INV-3002", 45050)])

    def test_two_field_key_separates_vendor_and_ref(self):
        self.assertEqual(self.remit(42, [("INV-3001", 1000, "ACH-1")])[0], 201)
        self.assertEqual(self.remit(77, [("INV-3003", 2000, "ACH-1")])[0], 201)
        self.assertEqual(self.remitted(42, "ACH-1"), {"number": ["INV-3001"], "paid_cents": [1000]})
        self.assertEqual(self.remitted(77, "ACH-1"), {"number": ["INV-3003"], "paid_cents": [2000]})
        self.assertEqual(self.remitted(42, "ACH-404"), {"number": [], "paid_cents": []})

    def test_line_for_another_vendors_invoice_is_rejected(self):
        # INV-3003 belongs to vendor 77: the inner join drops it, nothing is written.
        status, _, body = self.remit(42, [("INV-3001", 1000, "WIRE-9"), ("INV-3003", 5000, "WIRE-9")])
        self.assertEqual((status, body), (422, b"1 line(s) do not match an invoice of this vendor"))
        self.assertEqual(PG.psql("SELECT count(*) FROM remittances"), "0")

    def test_unknown_invoice_is_rejected(self):
        status, _, body = self.remit(42, [("INV-9999", 1000, "WIRE-10")])
        self.assertEqual((status, body), (422, b"1 line(s) do not match an invoice of this vendor"))

    def test_check_violation_rolls_back_the_whole_batch(self):
        status, _, body = self.remit(42, [("INV-3001", 1000, "WIRE-11"), ("INV-3002", 0, "WIRE-11")])
        self.assertEqual(status, 409, body)
        self.assertIn(b"row 1", body)
        self.assertIn(b"paid_cents", body)
        self.assertEqual(PG.psql("SELECT count(*) FROM remittances"), "0")

    def test_duplicate_submission_is_409_and_keeps_the_first(self):
        lines = [("INV-3001", 1000, "WIRE-12"), ("INV-3002", 2000, "WIRE-12")]
        self.assertEqual(self.remit(42, lines)[0], 201)
        status, _, body = self.remit(42, lines)
        self.assertEqual(status, 409, body)
        self.assertIn(b"row 0", body)
        self.assertEqual(PG.psql("SELECT count(*) FROM remittances"), "2")

    def test_malformed_advice_is_400(self):
        status, _, body = self.req("/vendors/42/remittances", "POST",
                                   b'{"number":["INV-3001"],"paid_cents":["lots"],"ref":["X"]}')
        self.assertEqual(status, 400, body)
        self.assertIn(b"paid_cents", body)
        status, _, _ = self.req("/vendors/acme/remittances", "POST", b"{}")
        self.assertEqual(status, 400)


class PoolConcurrencyTests(LedgerBase):
    env = {"PG_POOL_SIZE": "4"}

    def test_pool_size_bounds_database_concurrency_without_blocking_server(self):
        t0 = time.time()
        with concurrent.futures.ThreadPoolExecutor(9) as ex:
            slow = [ex.submit(self.req, "/slow/600") for _ in range(8)]
            time.sleep(0.15)
            p0 = time.time()
            ping = self.req("/ping")
            ping_latency = time.time() - p0
            peak = int(PG.psql("SELECT count(*) FROM pg_stat_activity WHERE application_name = 'llmlang' "
                               "AND state = 'active'"))
            results = [f.result()[0] for f in slow]
        elapsed = time.time() - t0
        self.assertEqual(results, [200] * 8)
        self.assertEqual(ping[2], b"pong")
        self.assertLess(ping_latency, 0.3, "server blocked while queries ran")
        self.assertLessEqual(peak, 4)
        self.assertGreaterEqual(elapsed, 1.15, "8 x 600ms on 4 connections needs two waves")
        self.assertLess(elapsed, 3.0)


class PoolExhaustionTests(LedgerBase):
    env = {"PG_POOL_SIZE": "2", "PG_ACQUIRE_TIMEOUT_MS": "300"}

    def test_waiters_time_out_with_503(self):
        with concurrent.futures.ThreadPoolExecutor(4) as ex:
            results = list(ex.map(lambda _: self.req("/slow/1500"), range(4)))
        statuses = sorted(r[0] for r in results)
        self.assertEqual(statuses, [200, 200, 503, 503])
        self.assertTrue(all(b"pool exhausted" in r[2] for r in results if r[0] == 503))
        import json
        self.assertEqual(json.loads(self.req("/pool")[2])["timeouts"], 2)


class StatementTimeoutTests(LedgerBase):
    env = {"PG_STATEMENT_TIMEOUT_MS": "300"}

    def test_runaway_query_cancelled_and_connection_reusable(self):
        t0 = time.time()
        status, _, body = self.req("/slow/5000")
        self.assertEqual(status, 504)
        self.assertIn(b"57014", body)
        self.assertLess(time.time() - t0, 2)
        self.assertEqual(self.req("/slow/10")[0], 200)


class ConnectionFailureTests(unittest.TestCase):
    def status_for(self, url, path="/vendors/42/totals", **env):
        srv = Server(dict({"APP_PORT": "0", "PG_URL": url, "PG_CONNECT_TIMEOUT_MS": "2000"}, **env),
                     bin_path=BIN, port_var="APP_PORT")
        try:
            t0 = time.time()
            status, _, body = srv.get(path)
            return status, body, time.time() - t0
        finally:
            srv.stop()

    def test_wrong_password(self):
        status, body, _ = self.status_for(PG.url(password="hunter2"))
        self.assertEqual(status, 503)
        self.assertIn(b"password authentication failed", body)
        self.assertNotIn(b"hunter2", body)

    def test_untrusted_server_certificate(self):
        status, body, _ = self.status_for(PG.url(ca="rogue-ca.crt"))
        self.assertEqual(status, 503)
        self.assertIn(b"certificate verify failed", body)

    def test_database_down(self):
        import socket
        s = socket.socket()
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
        s.close()
        status, body, elapsed = self.status_for(PG.url(port=port))
        self.assertEqual(status, 503)
        self.assertIn(b"connection failed", body)
        self.assertLess(elapsed, 2)

    def test_unresolvable_host(self):
        status, body, _ = self.status_for(PG.url(host="ledger-db.invalid"))
        self.assertEqual(status, 503)
        self.assertIn(b"cannot resolve host", body)

    def test_unsupported_url_scheme(self):
        status, body, _ = self.status_for("mysql://ap@localhost/ledger")
        self.assertEqual(status, 400)
        self.assertIn(b"postgresql://", body)


if __name__ == "__main__":
    unittest.main(verbosity=2)
