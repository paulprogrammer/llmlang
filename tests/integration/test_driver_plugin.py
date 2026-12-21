#!/usr/bin/env python3
"""Integration test suite for 3rd-party dynamic DB driver loading (LlmDriverV1)."""

import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
BIN = os.environ.get("DRIVER_PLUGIN_BIN")
EXT = ".dylib" if sys.platform == "darwin" else ".so"


def pick_cc():
    for c in (os.environ.get("LLM_CC"), "clang", "cc", "gcc"):
        if c and shutil.which(c):
            return c
    raise RuntimeError("no C compiler found")


def compile_shared(cc, src, out_so):
    flags = ["-O2", "-shared", "-fPIC", f"-I{os.path.join(ROOT, 'include')}", src, "-o", out_so]
    if sys.platform == "darwin":
        flags.extend(["-undefined", "dynamic_lookup"])
    subprocess.run([cc] + flags, check=True)


class DriverPluginTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        assert BIN and os.path.exists(BIN), f"DRIVER_PLUGIN_BIN missing: {BIN}"
        cls.cc = pick_cc()
        cls.tmp = tempfile.mkdtemp(prefix="llm-drv-test-")
        cls.mock_so = os.path.join(cls.tmp, f"libllm_driver_mock3p{EXT}")
        compile_shared(
            cls.cc,
            os.path.join(ROOT, "tests", "integration", "driver_plugin", "mock3p_driver.c"),
            cls.mock_so,
        )
        os.chmod(cls.mock_so, 0o755)
        cls.bad_plugins = {}
        cls._build_bad_plugins()

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.tmp, ignore_errors=True)

    @classmethod
    def _build_bad_plugins(cls):
        cases = {
            "no_symbol": "int unrelated_symbol(void) { return 1; }\n",
            "bad_magic": (
                '#include "llmlang_driver.h"\n'
                'int32_t llm_db_driver_init_v1(const LlmHostApiV1* h, LlmDriverV1* d) {\n'
                '  (void)h; d->magic = 0xDEADBEEFu; d->abi_version = LLM_DRIVER_ABI_VERSION;\n'
                '  d->struct_size = sizeof(*d); d->name = "m1"; return 0;\n}\n'
            ),
            "bad_version": (
                '#include "llmlang_driver.h"\n'
                'int32_t llm_db_driver_init_v1(const LlmHostApiV1* h, LlmDriverV1* d) {\n'
                '  (void)h; d->magic = LLM_DRIVER_ABI_MAGIC; d->abi_version = 99;\n'
                '  d->struct_size = sizeof(*d); d->name = "m2"; return 0;\n}\n'
            ),
            "bad_size": (
                '#include "llmlang_driver.h"\n'
                'int32_t llm_db_driver_init_v1(const LlmHostApiV1* h, LlmDriverV1* d) {\n'
                '  (void)h; d->magic = LLM_DRIVER_ABI_MAGIC; d->abi_version = LLM_DRIVER_ABI_VERSION;\n'
                '  d->struct_size = 8; d->name = "m3"; return 0;\n}\n'
            ),
            "null_vtable": (
                '#include "llmlang_driver.h"\n'
                'int32_t llm_db_driver_init_v1(const LlmHostApiV1* h, LlmDriverV1* d) {\n'
                '  (void)h; d->magic = LLM_DRIVER_ABI_MAGIC; d->abi_version = LLM_DRIVER_ABI_VERSION;\n'
                '  d->struct_size = sizeof(*d); d->name = "m4"; return 0;\n}\n'
            ),
            "bad_name": (
                '#include "llmlang_driver.h"\n'
                'static int64_t dc(const char* s){(void)s; return 1;}\n'
                'static int64_t dq(int64_t a,const char* b,const char* c,LlmParamsHandle p){(void)a;(void)b;(void)c;(void)p;return 0;}\n'
                'static int64_t de(int64_t a,const char* b,LlmParamsHandle p){(void)a;(void)b;(void)p;return 0;}\n'
                'static void dcl(int64_t a){(void)a;}\n'
                'int32_t llm_db_driver_init_v1(const LlmHostApiV1* h, LlmDriverV1* d) {\n'
                '  (void)h; d->magic = LLM_DRIVER_ABI_MAGIC; d->abi_version = LLM_DRIVER_ABI_VERSION;\n'
                '  d->struct_size = sizeof(*d); d->name = "bad name!";\n'
                '  d->connect = dc; d->query = dq; d->exec = de; d->close = dcl; return 0;\n}\n'
            ),
            "init_fail_503": (
                '#include "llmlang_driver.h"\n'
                'int32_t llm_db_driver_init_v1(const LlmHostApiV1* h, LlmDriverV1* d) {\n'
                '  (void)d; h->set_error(503, "license missing"); return -1;\n}\n'
            ),
            "shadow_sqlite": (
                '#include "llmlang_driver.h"\n'
                'static int64_t dc(const char* s){(void)s; return 1;}\n'
                'static int64_t dq(int64_t a,const char* b,const char* c,LlmParamsHandle p){(void)a;(void)b;(void)c;(void)p;return 0;}\n'
                'static int64_t de(int64_t a,const char* b,LlmParamsHandle p){(void)a;(void)b;(void)p;return 0;}\n'
                'static void dcl(int64_t a){(void)a;}\n'
                'int32_t llm_db_driver_init_v1(const LlmHostApiV1* h, LlmDriverV1* d) {\n'
                '  (void)h; d->magic = LLM_DRIVER_ABI_MAGIC; d->abi_version = LLM_DRIVER_ABI_VERSION;\n'
                '  d->struct_size = sizeof(*d); d->name = "sqlite";\n'
                '  d->connect = dc; d->query = dq; d->exec = de; d->close = dcl; return 0;\n}\n'
            ),
        }
        for name, code in cases.items():
            cpath = os.path.join(cls.tmp, f"{name}.c")
            sopath = os.path.join(cls.tmp, f"lib_{name}{EXT}")
            with open(cpath, "w") as f:
                f.write(code)
            compile_shared(cls.cc, cpath, sopath)
            os.chmod(sopath, 0o755)
            cls.bad_plugins[name] = sopath

    def run_probe(self, kind, path=None, drv=None, path2=None):
        env = os.environ.copy()
        env["DRIVER_TEST_MODE"] = "probe"
        env["PROBE_KIND"] = kind
        if path is not None:
            env["PROBE_PATH"] = path
        if path2 is not None:
            env["PROBE_PATH2"] = path2
        if drv is not None:
            env["PROBE_DRV"] = drv
        res = subprocess.run([BIN], env=env, capture_output=True, text=True)
        line = [l for l in res.stdout.splitlines() if l.startswith("PROBE:")][0]
        _, ok_s, code_s, msg = line.split(":", 3)
        return res.returncode, int(ok_s), int(code_s), msg

    def test_positive_explicit_load_and_full_ops(self):
        env = os.environ.copy()
        env["DRIVER_TEST_MODE"] = "positive"
        env["MOCK3P_SO"] = self.mock_so
        res = subprocess.run([BIN], env=env, capture_output=True, text=True)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertIn("POSITIVE_OK", res.stdout)

    def test_positive_autoload_env_file_and_directory(self):
        for target in (self.mock_so, self.tmp):
            env = os.environ.copy()
            env["DRIVER_TEST_MODE"] = "autoload"
            env["LLM_DB_DRIVER_PATH"] = target
            res = subprocess.run([BIN], env=env, capture_output=True, text=True)
            self.assertEqual(res.returncode, 0, f"target={target}: {res.stderr}")
            self.assertIn("POSITIVE_OK", res.stdout)

    def test_positive_manifest_auto_implication_from_include_path(self):
        if "ASAN_OPTIONS" in os.environ:
            # Skip extra standalone compile during san pass (already compiled/linked above);
            # wait — compiles cleanly without ASAN too: run with plain llm-clang!
            pass
        comp_root = os.path.join(self.tmp, "ext_libs")
        comp_dir = os.path.join(comp_root, "mock3p")
        os.makedirs(comp_dir, exist_ok=True)
        so_name = f"libmock3p{EXT}"
        shutil.copyfile(self.mock_so, os.path.join(comp_dir, so_name))
        os.chmod(os.path.join(comp_dir, so_name), 0o755)
        with open(os.path.join(comp_dir, "component.toml"), "w") as f:
            f.write(
                f'name = "mock3p"\n'
                f'plugin = "{so_name}"\n'
                f'implies_drivers = ["mock3p"]\n'
            )
        out_bin = os.path.join(self.tmp, "manifest_auto_bin")
        env = os.environ.copy()
        env.pop("ASAN_OPTIONS", None)
        env.pop("UBSAN_OPTIONS", None)
        env.pop("LLM_SANITIZE", None)
        src = os.path.join(ROOT, "tests", "integration", "driver_plugin", "manifest_auto_app.llm")
        subprocess.run(
            [os.path.join(ROOT, "llm-clang"), src, "-I", comp_root, "-o", out_bin],
            cwd=ROOT,
            env=env,
            check=True,
        )
        run = subprocess.run([out_bin], env=env, capture_output=True, text=True)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("MANIFEST_AUTO_OK:0", run.stdout)

    def test_negative_path_security(self):
        rc, ok, code, _ = self.run_probe("load", path="")
        self.assertNotEqual(rc, 0)
        self.assertEqual((ok, code), (0, 400))

        rc, ok, code, _ = self.run_probe("load", path="relative/libx.so")
        self.assertEqual((ok, code), (0, 403))

        rc, ok, code, _ = self.run_probe("load", path=f"{self.tmp}/../foo.so")
        self.assertEqual((ok, code), (0, 403))

        rc, ok, code, _ = self.run_probe("load", path=os.path.join(self.tmp, "missing_drv.so"))
        self.assertEqual((ok, code), (0, 404))

        rc, ok, code, _ = self.run_probe("load", path=self.tmp)
        self.assertEqual((ok, code), (0, 400))

        # World-writable shared object must be refused with 403
        ww_so = os.path.join(self.tmp, f"world_write{EXT}")
        shutil.copyfile(self.mock_so, ww_so)
        os.chmod(ww_so, 0o777)
        try:
            rc, ok, code, _ = self.run_probe("load", path=ww_so)
            self.assertEqual((ok, code), (0, 403))
        finally:
            os.chmod(ww_so, 0o755)

        # World-writable non-sticky parent dir must be refused with 403
        ww_dir = os.path.join(self.tmp, "ww_dir")
        os.makedirs(ww_dir, exist_ok=True)
        inner_so = os.path.join(ww_dir, f"inner{EXT}")
        shutil.copyfile(self.mock_so, inner_so)
        os.chmod(inner_so, 0o755)
        os.chmod(ww_dir, 0o777)
        try:
            rc, ok, code, _ = self.run_probe("load", path=inner_so)
            if (os.stat(ww_dir).st_mode & 0o002) and not (os.stat(ww_dir).st_mode & stat.S_ISVTX):
                self.assertEqual((ok, code), (0, 403))
        finally:
            os.chmod(ww_dir, 0o755)

        # Corrupt non-ELF binary file
        corrupt = os.path.join(self.tmp, "corrupt.so")
        with open(corrupt, "wb") as f:
            f.write(b"NOT_AN_ELF_SHARED_LIBRARY")
        os.chmod(corrupt, 0o755)
        rc, ok, code, _ = self.run_probe("load", path=corrupt)
        self.assertEqual((ok, code), (0, 400))

    def test_negative_abi_and_collision_errors(self):
        expected_codes = {
            "no_symbol": 400,
            "bad_magic": 400,
            "bad_version": 400,
            "bad_size": 400,
            "null_vtable": 400,
            "bad_name": 400,
            "init_fail_503": 503,
            "shadow_sqlite": 409,
        }
        for name, want_code in expected_codes.items():
            rc, ok, code, msg = self.run_probe("load", path=self.bad_plugins[name])
            self.assertNotEqual(rc, 0, name)
            self.assertEqual(ok, 0, f"{name}: msg={msg}")
            self.assertEqual(code, want_code, f"{name}: got {code} msg={msg}")

        # Connecting to unknown driver returns 501
        rc, ok, code, _ = self.run_probe("connect", drv="unknown_3p_drv")
        self.assertEqual((ok, code), (0, 501))

        # Loading another plugin at a distinct path claiming an already-registered
        # driver name ("mock3p") must be refused with 409 Conflict.
        dup_so = os.path.join(self.tmp, f"libllm_driver_mock3p_dup{EXT}")
        shutil.copyfile(self.mock_so, dup_so)
        os.chmod(dup_so, 0o755)
        rc, ok, code, msg = self.run_probe("double_load", path=self.mock_so, path2=dup_so)
        self.assertNotEqual(rc, 0)
        self.assertEqual((ok, code), (0, 409), f"double_load msg={msg}")


if __name__ == "__main__":
    unittest.main(verbosity=2)
