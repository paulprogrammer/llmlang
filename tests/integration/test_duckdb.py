#!/usr/bin/env python3
"""duckdb component integration tests.

Drives tests/integration/duckdb/spend_analytics.llm (SPEND_APP_BIN): an
accounts-payable spend-analytics service on a DuckDB file. Covers exact
DECIMAL money, dates, NULLs, BLOB receipts, transactions, CSV bulk import,
error mapping (409 constraints, 400 bad input, 404 missing files, 413 row
cap, 504 statement timeout, 503 locked database) and that a long query
parks only its own task.
"""
import json
import os
import shutil
import sys
import tempfile
import threading
import time
import unittest
import urllib.parse

sys.path.insert(0, os.path.dirname(__file__))
from test_http_server import Server  # noqa: E402

BIN = os.environ.get("SPEND_APP_BIN", "target/spend_analytics")


class SpendApp:
    """One server process on one DuckDB file."""

    def __init__(self, db_path, extra=None):
        env = {"DUCK_URL": db_path}
        env.update(extra or {})
        self.srv = Server(env, bin_path=BIN, port_var="APP_PORT")

    def stop(self):
        self.srv.stop()

    def call(self, path, method="GET", body=None, headers=None, timeout=10):
        status, _, data = self.srv.get(path, method, body, headers, timeout=timeout)
        return status, data

    def setup(self):
        status, body = self.call("/setup", "POST")
        assert status == 201, body

    def pay(self, pid, vendor, amount, paid_on, memo=""):
        return self.call("/payments", "POST", b"", {
            "X-Id": str(pid), "X-Vendor": vendor, "X-Amount": amount,
            "X-Paid-On": paid_on, "X-Memo": memo})

    def lines(self, path):
        status, body = self.call(path)
        assert status == 200, (status, body)
        return [line.split("|") for line in body.decode().splitlines()]


class DuckDBBase(unittest.TestCase):
    extra_env = None

    @classmethod
    def setUpClass(cls):
        cls.dir = tempfile.mkdtemp(prefix="duckdb-it-")
        cls.db = os.path.join(cls.dir, "ap.duckdb")
        cls.app = SpendApp(cls.db, cls.extra_env)
        cls.app.setup()

    @classmethod
    def tearDownClass(cls):
        cls.app.stop()
        shutil.rmtree(cls.dir, ignore_errors=True)


class PaymentsAndReports(DuckDBBase):
    @classmethod
    def setUpClass(cls):
        super().setUpClass()
        a = cls.app
        # November and December activity for three suppliers.
        for pid, vendor, amount, day, memo in [
            (1001, "Acme Paper", "1249.99", "2026-11-04", "PO-7731"),
            (1002, "Acme Paper", "0.10", "2026-11-18", ""),
            (1003, "Acme Paper", "0.20", "2026-12-02", "rounding check"),
            (1004, "Globex Freight", "18500.00", "2026-11-30", "Q4 lanes"),
            (1005, "Initech Facilities", "312.45", "2026-12-09", "HVAC filter"),
        ]:
            status, body = a.pay(pid, vendor, amount, day, memo)
            assert status == 201, body

    def test_vendor_total_is_exact_decimal(self):
        # 1249.99 + 0.10 + 0.20 must be 1250.29, never 1250.2900000000002.
        rows = self.app.lines("/spend/vendor/" + urllib.parse.quote("Acme Paper"))
        self.assertEqual(rows, [["Acme Paper", "3", "1250.29", "2026-12-02"]])

    def test_unknown_vendor_is_404(self):
        status, body = self.app.call("/spend/vendor/" + urllib.parse.quote("Umbrella Corp"))
        self.assertEqual(status, 404)
        self.assertIn(b"no payments", body)

    def test_vendor_name_is_a_bound_parameter(self):
        # A quote in the name is data, never SQL.
        status, _ = self.app.call("/spend/vendor/" + urllib.parse.quote("x' OR '1'='1"))
        self.assertEqual(status, 404)

    def since(self, vendor, month):
        status, body = self.app.call("/spend/vendor/" + urllib.parse.quote(vendor) + "/since/" + month)
        self.assertEqual(status, 200, body)
        return json.loads(body)

    def test_named_params_repeat_and_skip_a_field(self):
        # :vendor appears twice, :note never (the statement has no ?1).
        # total is DECIMAL cast to text by the SQL, declared money in the
        # row shape: jp parses it and writes an exact JSON number.
        self.assertEqual(self.since("Acme Paper", "2026-12"), {"paid_count": [1], "paid_total": [0.20]})
        self.assertEqual(self.since("Acme Paper", "2026-11"), {"paid_count": [3], "paid_total": [1250.29]})

    def test_named_params_no_match_and_quoted_vendor(self):
        self.assertEqual(self.since("Umbrella Corp", "2026-01"), {"paid_count": [0], "paid_total": [0]})
        # A quote in the name is data, never SQL.
        self.assertEqual(self.since("x' OR '1'='1", "2000-01")["paid_count"], [0])

    def test_top_vendors_ordered_by_spend_with_limit(self):
        rows = self.app.lines("/spend/top/2")
        self.assertEqual([r[0] for r in rows], ["Globex Freight", "Acme Paper"])
        self.assertEqual(rows[0][2], "18500.00")

    def test_top_with_non_numeric_limit_is_400(self):
        status, _ = self.app.call("/spend/top/ten")
        self.assertEqual(status, 400)

    def test_monthly_rollup(self):
        rows = {r[0]: r[1:] for r in self.app.lines("/spend/monthly")}
        self.assertEqual(rows["2026-11"], ["3", "19750.09"])
        self.assertEqual(rows["2026-12"], ["2", "312.65"])

    def test_empty_memo_is_stored_as_null(self):
        rows = {r[0]: r for r in self.app.lines("/payments")}
        self.assertEqual(rows["1002"][4], "<null>")
        self.assertEqual(rows["1001"][4], "PO-7731")
        self.assertEqual(rows["1005"][3], "2026-12-09")


class Constraints(DuckDBBase):
    def test_duplicate_payment_id_is_409(self):
        self.assertEqual(self.app.pay(2001, "Acme Paper", "10.00", "2026-12-01")[0], 201)
        status, body = self.app.pay(2001, "Acme Paper", "10.00", "2026-12-01", "resubmitted")
        self.assertEqual(status, 409)
        self.assertIn(b"primary key", body.lower())

    def test_non_positive_amount_violates_check_409(self):
        status, body = self.app.pay(2002, "Acme Paper", "-45.00", "2026-12-01", "credit memo")
        self.assertEqual(status, 409)
        self.assertIn(b"CHECK", body)

    def test_impossible_date_is_400(self):
        status, body = self.app.pay(2003, "Acme Paper", "45.00", "2026-13-45")
        self.assertEqual(status, 400)
        self.assertIn(b"Conversion", body)

    def test_amount_that_is_not_a_number_is_400(self):
        status, _ = self.app.pay(2004, "Acme Paper", "forty-five", "2026-12-01")
        self.assertEqual(status, 400)

    def test_amount_overflowing_decimal_14_2_is_400(self):
        status, _ = self.app.pay(2005, "Acme Paper", "123456789012345.00", "2026-12-01")
        self.assertEqual(status, 400)

    def test_failed_write_leaves_no_row(self):
        self.app.pay(2006, "Hooli", "-1.00", "2026-12-01")
        self.assertEqual(self.app.call("/spend/vendor/Hooli")[0], 404)


class Transactions(DuckDBBase):
    def test_batch_commits_both_payments(self):
        status, body = self.app.call("/batches", "POST", b"", {"X-Id1": "3001", "X-Id2": "3002"})
        self.assertEqual(status, 201, body)
        rows = self.app.lines("/spend/vendor/" + urllib.parse.quote("Globex Freight"))
        self.assertEqual(rows[0][1:3], ["2", "375.50"])

    def test_batch_with_duplicate_rolls_back_entirely(self):
        self.assertEqual(self.app.pay(3100, "Vandelay Imports", "99.00", "2026-12-01")[0], 201)
        # The second insert collides with 3100: the first must not survive.
        status, _ = self.app.call("/batches", "POST", b"", {"X-Id1": "3101", "X-Id2": "3100"})
        self.assertEqual(status, 409)
        ids = [r[0] for r in self.app.lines("/payments")]
        self.assertNotIn("3101", ids)
        self.assertIn("3100", ids)
        # The connection was released cleanly: later writes still work.
        self.assertEqual(self.app.pay(3102, "Vandelay Imports", "1.00", "2026-12-02")[0], 201)


class CsvImport(DuckDBBase):
    def write(self, name, text):
        path = os.path.join(self.dir, name)
        with open(path, "w") as f:
            f.write(text)
        return path

    def test_bank_export_imports_every_row(self):
        rows = ["id,vendor,amount,paid_on,memo"]
        rows += [f"{5000 + i},Stark Logistics,{100 + i}.{i % 100:02d},2026-10-{1 + i % 28:02d},batch-{i // 50}"
                 for i in range(250)]
        path = self.write("bank_export.csv", "\n".join(rows) + "\n")
        status, body = self.app.call("/imports", "POST", b"", {"X-Path": path})
        self.assertEqual((status, body), (201, b"imported 250"))
        expected = sum(100 + i + (i % 100) / 100 for i in range(250))
        total = self.app.lines("/spend/vendor/" + urllib.parse.quote("Stark Logistics"))[0]
        self.assertEqual(total[1], "250")
        self.assertEqual(total[2], f"{expected:.2f}")

    def test_missing_export_file_is_404(self):
        status, body = self.app.call("/imports", "POST", b"", {"X-Path": os.path.join(self.dir, "nope.csv")})
        self.assertEqual(status, 404)
        self.assertIn(b"No files found", body)

    def test_malformed_export_is_400_and_imports_nothing(self):
        path = self.write("bad.csv", "id,vendor,amount,paid_on,memo\n6001,Wayne Enterprises,10.00,2026-10-01,ok\n"
                                     "6002,Wayne Enterprises,ten dollars,2026-10-02,bad\n")
        status, _ = self.app.call("/imports", "POST", b"", {"X-Path": path})
        self.assertEqual(status, 400)
        self.assertEqual(self.app.call("/spend/vendor/" + urllib.parse.quote("Wayne Enterprises"))[0], 404)

    def test_export_reusing_an_existing_id_is_409(self):
        self.app.pay(7001, "Cyberdyne", "5.00", "2026-10-01")
        path = self.write("dup.csv", "id,vendor,amount,paid_on,memo\n7001,Cyberdyne,5.00,2026-10-01,dup\n")
        self.assertEqual(self.app.call("/imports", "POST", b"", {"X-Path": path})[0], 409)


class Receipts(DuckDBBase):
    def test_binary_receipt_roundtrip(self):
        # PNG header plus NUL bytes and every byte value.
        png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" + bytes(range(256)) * 300
        self.assertEqual(self.app.call("/receipts/88", "PUT", png)[0], 201)
        status, data = self.app.call("/receipts/88")
        self.assertEqual(status, 200)
        self.assertEqual(data, png)

    def test_missing_receipt_is_404(self):
        self.assertEqual(self.app.call("/receipts/404404")[0], 404)

    def test_duplicate_receipt_is_409(self):
        self.app.call("/receipts/89", "PUT", b"\x00scan")
        self.assertEqual(self.app.call("/receipts/89", "PUT", b"\x00rescan")[0], 409)


class Persistence(unittest.TestCase):
    def test_data_survives_restart(self):
        d = tempfile.mkdtemp(prefix="duckdb-it-")
        try:
            db = os.path.join(d, "ledger.duckdb")
            a = SpendApp(db)
            a.setup()
            a.pay(9001, "Acme Paper", "77.70", "2026-12-15", "year-end")
            a.stop()
            b = SpendApp(db)
            try:
                self.assertEqual(b.lines("/payments"), [["9001", "Acme Paper", "77.70", "2026-12-15", "year-end"]])
            finally:
                b.stop()
        finally:
            shutil.rmtree(d, ignore_errors=True)


class Limits(DuckDBBase):
    extra_env = {"DUCKDB_MAX_ROWS": "3", "DUCKDB_STATEMENT_TIMEOUT_MS": "300"}

    def test_result_over_row_cap_is_413(self):
        for i in range(5):
            self.app.pay(8000 + i, "Acme Paper", "1.00", "2026-12-01")
        status, body = self.app.call("/payments")
        self.assertEqual(status, 413)
        self.assertIn(b"DUCKDB_MAX_ROWS", body)
        # An aggregate over the same rows stays within the cap.
        self.assertEqual(self.app.lines("/spend/top/1")[0][1], "5")

    def test_runaway_query_is_interrupted_with_504(self):
        t0 = time.time()
        status, body = self.app.call("/work/2000000000")
        took = time.time() - t0
        self.assertEqual(status, 504, body)
        self.assertLess(took, 3.0)
        # The connection pool is not poisoned by the interrupt.
        self.assertEqual(self.app.call("/work/1000")[0], 200)


class Concurrency(DuckDBBase):
    def test_long_query_does_not_block_other_requests(self):
        result = {}

        def heavy():
            result["work"] = self.app.call("/work/600000000", timeout=30)

        t = threading.Thread(target=heavy)
        t.start()
        time.sleep(0.2)
        t0 = time.time()
        self.assertEqual(self.app.call("/health")[0], 200)
        health_took = time.time() - t0
        t.join(30)
        self.assertEqual(result["work"][0], 200)
        self.assertEqual(result["work"][1], str(sum(i % 7 for i in range(7)) * (600000000 // 7) +
                                                sum(i % 7 for i in range(600000000 % 7))).encode())
        self.assertLess(health_took, 0.5)

    def test_parallel_writers_all_land(self):
        errors = []

        def writer(base):
            for i in range(10):
                s, b = self.app.pay(base + i, "Parallel Supply", "2.50", "2026-12-10")
                if s != 201:
                    errors.append((s, b))

        threads = [threading.Thread(target=writer, args=(10000 + k * 100,)) for k in range(6)]
        for t in threads:
            t.start()
        for t in threads:
            t.join(60)
        self.assertEqual(errors, [])
        row = self.app.lines("/spend/vendor/" + urllib.parse.quote("Parallel Supply"))[0]
        self.assertEqual(row[1:3], ["60", "150.00"])


class Opening(unittest.TestCase):
    def test_unknown_option_is_400(self):
        d = tempfile.mkdtemp(prefix="duckdb-it-")
        try:
            a = SpendApp(os.path.join(d, "x.duckdb") + "?no_such_setting=1")
            try:
                status, body = a.call("/setup", "POST")
                self.assertEqual(status, 400)
                self.assertIn(b"no_such_setting", body)
            finally:
                a.stop()
        finally:
            shutil.rmtree(d, ignore_errors=True)

    def test_read_only_database_rejects_writes(self):
        d = tempfile.mkdtemp(prefix="duckdb-it-")
        try:
            db = os.path.join(d, "ro.duckdb")
            w = SpendApp(db)
            w.setup()
            w.stop()
            r = SpendApp(db + "?access_mode=READ_ONLY")
            try:
                self.assertEqual(r.lines("/payments"), [])
                status, body = r.pay(1, "Acme Paper", "1.00", "2026-12-01")
                self.assertEqual(status, 400)
                self.assertIn(b"read-only", body.lower())
            finally:
                r.stop()
        finally:
            shutil.rmtree(d, ignore_errors=True)

    def test_database_locked_by_another_process_is_503(self):
        d = tempfile.mkdtemp(prefix="duckdb-it-")
        try:
            db = os.path.join(d, "shared.duckdb")
            first = SpendApp(db)
            first.setup()
            second = SpendApp(db)
            try:
                status, body = second.call("/payments")
                self.assertEqual(status, 503)
                self.assertIn(b"lock", body.lower())
                # The owner is unaffected.
                self.assertEqual(first.lines("/payments"), [])
            finally:
                second.stop()
                first.stop()
        finally:
            shutil.rmtree(d, ignore_errors=True)

    def test_unwritable_location_is_503(self):
        a = SpendApp("/proc/no-such-dir/ap.duckdb")
        try:
            self.assertEqual(a.call("/setup", "POST")[0], 503)
        finally:
            a.stop()


if __name__ == "__main__":
    unittest.main(verbosity=2)
