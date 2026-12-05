//! Compiles Amber's C sources (csrc/, its wasm32 build plus csrc/xous/) into a
//! static library, and embeds the standard library scripts (k/*.k) in its
//! in-memory file store.
//!
//! For the device (riscv32) this needs a clang with the RISC-V target; Apple's
//! doesn't have one. It defaults to Homebrew's LLVM (`brew install llvm`);
//! set AMBER_CC (and AMBER_AR) to use another. Hosted builds use the system cc.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

const LLVM_BIN: &str = "/opt/homebrew/opt/llvm/bin";

fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let target = env::var("TARGET").unwrap();
    let riscv = target.starts_with("riscv32");

    println!("cargo:rerun-if-changed=csrc");
    println!("cargo:rerun-if-changed=k");
    println!("cargo:rerun-if-env-changed=AMBER_CC");
    println!("cargo:rerun-if-env-changed=AMBER_AR");

    gen_fs(&out.join("o/w/fs.h"));

    let mut b = cc::Build::new();
    if riscv {
        let cc = env::var("AMBER_CC").unwrap_or_else(|_| format!("{}/clang", LLVM_BIN));
        let ar = env::var("AMBER_AR").unwrap_or_else(|_| format!("{}/llvm-ar", LLVM_BIN));
        if !Path::new(&cc).exists() {
            panic!(
                "amber-engine: no RISC-V C compiler at {}. Run `brew install llvm`, or set AMBER_CC to a clang \
                 that has the riscv32 target.",
                cc
            );
        }
        b.compiler(&cc).archiver(&ar);
        // the Precursor's VexRiscv: RV32IMAC, no FPU, no misaligned loads or stores
        b.flag("--target=riscv32-unknown-elf").flag("-march=rv32imac").flag("-mabi=ilp32");
        b.flag("-mcmodel=medany").flag("-fno-pic");
        b.flag("-ffreestanding");
        // Amber uses __int128 (overflow checks, hashing); wasm32 has it, riscv32 needs asking.
        // Its operations become calls (__multi3 ...) that compiler_builtins provides.
        b.flag("-fforce-enable-int128");
    }
    // Amber's own minimal headers (csrc/wsys) instead of the system's: the
    // compiler's builtin headers (stddef.h, stdarg.h ...) stay visible.
    b.flag("-nostdlibinc");
    b.include("csrc/wsys");
    b.include(&out); // o/w/fs.h
    b.include("csrc");
    b.define("wasm", None).define("xous", None);
    // no main(): the program is the Rust side (0.c guards its main on this)
    b.define("ldstatic", None);
    let shim = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("csrc/xous/xous_shim.h");
    b.flag("-include").flag(shim.to_str().unwrap());
    // build.sh's flags, less -O3/-flto/-pthread; -fwrapv matters: k's integer maths wraps
    for f in [
        "-fsigned-char",
        "-fwrapv",
        "-fno-math-errno",
        "-fno-signed-zeros",
        "-ffp-contract=off",
        "-fno-stack-protector",
        "-fomit-frame-pointer",
        "-ffunction-sections",
        "-fdata-sections",
        "-w",
    ] {
        b.flag(f);
    }
    b.opt_level(2).debug(false).warnings(false);

    let mut srcs: Vec<PathBuf> = fs::read_dir("csrc")
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().map_or(false, |e| e == "c"))
        .collect();
    srcs.sort();
    srcs.push(PathBuf::from("csrc/xous/glue.c"));
    b.files(&srcs);
    b.compile("amber");
}

/// The file store's initial entries, in the form src/0.c includes them: one
/// `{.a=bytes,.p="name",.n=len},` per standard-library script. The bytes are
/// writable (Amber may write over a file it opened).
fn gen_fs(path: &Path) {
    let mut ks: Vec<PathBuf> = fs::read_dir("k")
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().map_or(false, |e| e == "k"))
        .collect();
    ks.sort();
    let mut s = String::new();
    for k in ks {
        let name = k.file_name().unwrap().to_str().unwrap();
        let data = fs::read(&k).unwrap();
        write!(s, "{{.a=(C[]){{").unwrap();
        for (i, byte) in data.iter().enumerate() {
            if i % 32 == 0 {
                s.push('\n');
            }
            write!(s, "{},", byte).unwrap();
        }
        writeln!(s, "0}},.p=\"{}\",.n={}}},", name, data.len()).unwrap();
    }
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, s).unwrap();
}
