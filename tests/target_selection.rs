#![cfg(feature = "codegen")]
//! `--target` selection and the backends compiled into llmlang (Cargo
//! features target-x86, target-aarch64, target-riscv). Runs the built
//! compiler binary and inspects the ELF objects it writes.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const ELF_X86_64: u16 = 0x3E;
const ELF_AARCH64: u16 = 0xB7;
const ELF_RISCV: u16 = 0xF3;

// A small payables program: a helper, recursion and string building, so the
// object has real code and relocations, not just an empty main.
const PROGRAM: &str = r#"// Sum of invoice line amounts in cents.
: total:int n:int acc:int
    ? = $ n 0
        $ acc
        @2 total - $ n 1 + $ acc * $ n 1250

: label:str cents:int
    sc "total due: " str $ cents

: main:int
    L t @2 total 12 0
    L s @1 label $ t
    ? = sl $ s 17
        0
        1
"#;

struct Work {
    dir: PathBuf,
}

impl Work {
    fn new(name: &str) -> Work {
        let dir = std::env::temp_dir().join(format!("llmlang-target-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("payables.llm"), PROGRAM).unwrap();
        Work { dir }
    }

    fn compile(&self, args: &[&str]) -> (i32, String, PathBuf) {
        let out = self.dir.join("out.o");
        let _ = fs::remove_file(&out);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_llmlang"));
        cmd.arg(self.dir.join("payables.llm")).args(args).arg("-o").arg(&out);
        let o = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&o.stderr).into_owned();
        (o.status.code().unwrap_or(-1), stderr, out)
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn elf_machine(path: &PathBuf) -> u16 {
    let b = fs::read(path).unwrap();
    assert_eq!(&b[0..4], b"\x7fELF", "not an ELF object");
    assert_eq!(b[4], 2, "not a 64-bit ELF");
    u16::from_le_bytes([b[18], b[19]])
}

fn has_symbol(path: &PathBuf, name: &str) -> bool {
    let b = fs::read(path).unwrap();
    let needle = format!("{}\0", name);
    b.windows(needle.len()).any(|w| w == needle.as_bytes())
}

#[allow(dead_code)]
fn host_machine() -> u16 {
    match std::env::consts::ARCH {
        "x86_64" => ELF_X86_64,
        "aarch64" => ELF_AARCH64,
        "riscv64" => ELF_RISCV,
        other => panic!("unexpected host {}", other),
    }
}

#[test]
fn version_lists_the_built_backends() {
    let o = Command::new(env!("CARGO_BIN_EXE_llmlang")).arg("--version").output().unwrap();
    let text = String::from_utf8_lossy(&o.stdout);
    let line = text.lines().find(|l| l.contains("Targets:")).expect("Targets line");
    assert_eq!(line.contains("x86"), cfg!(feature = "target-x86"), "{}", line);
    assert_eq!(line.contains("aarch64"), cfg!(feature = "target-aarch64"), "{}", line);
    assert_eq!(line.contains("riscv"), cfg!(feature = "target-riscv"), "{}", line);
    assert!(!line.contains("webassembly"), "{}", line);
}

#[test]
fn default_build_targets_the_host() {
    let w = Work::new("host");
    let (rc, err, out) = w.compile(&[]);
    assert_eq!(rc, 0, "{}", err);
    assert!(out.exists());
    // Host objects are Mach-O on macOS; the format check is Linux-only.
    if cfg!(target_os = "linux") {
        assert_eq!(elf_machine(&out), host_machine());
        assert!(has_symbol(&out, "main"));
    }
}

#[test]
fn explicit_host_keyword() {
    let w = Work::new("hostkw");
    let (rc, err, out) = w.compile(&["--target", "host"]);
    assert_eq!(rc, 0, "{}", err);
    assert!(out.exists());
    if cfg!(target_os = "linux") {
        assert_eq!(elf_machine(&out), host_machine());
    }
}

#[cfg(feature = "target-aarch64")]
#[test]
fn cross_compiles_for_aarch64_linux() {
    let w = Work::new("a64");
    let (rc, err, out) = w.compile(&["--target", "aarch64-unknown-linux-gnu"]);
    assert_eq!(rc, 0, "{}", err);
    assert_eq!(elf_machine(&out), ELF_AARCH64);
    assert!(has_symbol(&out, "main"));
}

#[cfg(feature = "target-x86")]
#[test]
fn x86_64_with_equals_form() {
    let w = Work::new("x86");
    let (rc, err, out) = w.compile(&["--target=x86_64-unknown-linux-gnu"]);
    assert_eq!(rc, 0, "{}", err);
    assert_eq!(elf_machine(&out), ELF_X86_64);
}

#[cfg(feature = "target-riscv")]
#[test]
fn cross_compiles_for_riscv64_when_built_in() {
    let w = Work::new("rv");
    let (rc, err, out) = w.compile(&["--target", "riscv64-unknown-linux-gnu"]);
    assert_eq!(rc, 0, "{}", err);
    assert_eq!(elf_machine(&out), ELF_RISCV);
}

#[cfg(not(feature = "target-riscv"))]
#[test]
fn backend_not_built_in_says_how_to_enable_it() {
    let w = Work::new("norv");
    let (rc, err, out) = w.compile(&["--target", "riscv64-unknown-linux-gnu"]);
    assert_eq!(rc, 1);
    assert!(err.contains("E021") && err.contains("--features target-riscv"), "{}", err);
    assert!(!out.exists(), "no object for a rejected target");
}

#[test]
fn thirty_two_bit_and_wasm_targets_are_rejected() {
    let w = Work::new("32");
    for t in ["armv7-unknown-linux-gnueabihf", "i686-unknown-linux-gnu", "wasm32-unknown-unknown"] {
        let (rc, err, out) = w.compile(&["--target", t]);
        assert_eq!(rc, 1, "{}", t);
        assert!(err.contains("E021") && err.contains("64-bit"), "{}: {}", t, err);
        assert!(!out.exists());
    }
}

#[test]
fn malformed_or_missing_triple_is_rejected() {
    let w = Work::new("bad");
    let (rc, err, _) = w.compile(&["--target", "linux"]);
    assert_eq!(rc, 1);
    assert!(err.contains("not a target triple"), "{}", err);
    // `--target` followed by another flag has no value.
    let (rc, err, _) = w.compile(&["--target", "--emit-sig"]);
    assert_eq!(rc, 1);
    assert!(err.contains("--target requires a triple"), "{}", err);
}
