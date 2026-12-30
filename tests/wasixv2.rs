//! End-to-end tests for `TARGET=wasm32-wasixv2`: compile and link C and C++
//! programs with the real toolchain and check the modules' imports.
//!
//! It needs the v2 LLVM fork and the libc2 sysroot, found the same way wasixcc
//! finds them (`WASIXCC_LLVM_LOCATION` or `~/.wasixcc/llvm-wasixv2`,
//! `WASIXCC_SYSROOT` or `~/.wasixcc/sysroot/sysroot-wasixv2`). Without them the
//! test is skipped, unless `WASIXCC_TEST_WASIXV2_REQUIRED=1`. The side module tests
//! also need `sysroot-wasixv2-ehpic` next to that sysroot, and are always skipped
//! without it: no release has it yet.

// Spawns host processes, which a WASIX test module can't do.
#![cfg(all(unix, not(target_family = "wasm")))]

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

const PROGRAM: &str = r#"
#include <setjmp.h>
#include <stdio.h>

static jmp_buf env;

static void jump(int value) { longjmp(env, value); }

int main(int argc, char **argv) {
    (void)argv;
    int value = setjmp(env);
    if (value < 3)
        jump(value + 1);
    /* binary128 long double arithmetic and printf need compiler-rt builtins */
    long double third = (long double)argc / 3;
    printf("hello from wasixv2: setjmp %d, %.3Lf\n", value, third);
    return 0;
}
"#;

fn home() -> PathBuf {
    PathBuf::from(env::var_os("HOME").expect("HOME is not set"))
}

fn llvm_location() -> PathBuf {
    env::var_os("WASIXCC_LLVM_LOCATION")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".wasixcc/llvm-wasixv2"))
}

fn sysroot_location() -> PathBuf {
    if let Some(sysroot) = env::var_os("WASIXCC_SYSROOT") {
        return sysroot.into();
    }
    env::var_os("WASIXCC_SYSROOT_PREFIX")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".wasixcc/sysroot"))
        .join("sysroot-wasixv2")
}

fn required() -> bool {
    env::var("WASIXCC_TEST_WASIXV2_REQUIRED").is_ok_and(|v| v == "1")
}

fn toolchain_available() -> bool {
    let missing: Vec<PathBuf> = [
        llvm_location().join("bin/clang"),
        sysroot_location().join("lib/wasm32-wasixv2/libc.a"),
    ]
    .into_iter()
    .filter(|path| !path.exists())
    .collect();

    if missing.is_empty() {
        return true;
    }
    if required() {
        panic!("wasm32-wasixv2 toolchain not found: {missing:?}");
    }
    eprintln!("skipping: wasm32-wasixv2 toolchain not found: {missing:?}");
    false
}

// wasixcc and wasix++ are the wasixccenv binary run under another name.
fn tool(dir: &Path, name: &str) -> Command {
    let link = dir.join(name);
    if !link.exists() {
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_wasixccenv"), &link).unwrap();
    }
    let mut command = Command::new(link);
    command.current_dir(dir);
    command
}

fn wasixcc(dir: &Path) -> Command {
    tool(dir, "wasixcc")
}

fn run(mut command: Command) {
    let status = command.status().unwrap();
    assert!(status.success(), "{command:?} failed with {status}");
}

#[test]
fn compile_and_link_c_for_wasixv2() {
    if !toolchain_available() {
        return;
    }

    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("hello.c"), PROGRAM).unwrap();

    // One step, selected by the TARGET setting.
    let mut command = wasixcc(dir);
    command.args(["-sTARGET=wasm32-wasixv2", "-O1", "hello.c", "-o", "a.wasm"]);
    run(command);

    // Separate compile and link, selected by --target as CMake passes it, and
    // with -fno-exceptions, which must keep setjmp working.
    let mut command = wasixcc(dir);
    command.args([
        "--target=wasm32-wasixv2",
        "-fno-exceptions",
        "-c",
        "hello.c",
        "-o",
        "hello.o",
    ]);
    run(command);
    let mut command = wasixcc(dir);
    command.args(["--target=wasm32-wasixv2", "hello.o", "-o", "b.wasm"]);
    run(command);

    for wasm in ["a.wasm", "b.wasm"] {
        let bytes = std::fs::read(dir.join(wasm)).unwrap();
        let imports = imports(&bytes);
        assert!(
            imports.contains(&("env".to_string(), "memory".to_string())),
            "{wasm} does not import env.memory: {imports:?}"
        );
        for (module, name) in &imports {
            assert!(
                (module == "env" && name == "memory") || module == "wasix_v2",
                "{wasm} has an unexpected import {module}.{name}"
            );
        }
    }
}

const CXX_PROGRAM: &str = r#"
#include <iostream>
#include <stdexcept>
#include <string>
#include <thread>

static int parse(const std::string &text) { return std::stoi(text); }

int main() {
    int value = 0;
    try {
        value = parse("not a number");
    } catch (const std::invalid_argument &) {
        value = 42;
    }
    std::thread worker([&] { value += 1; });
    worker.join();
    std::cout << "hello from wasixv2 C++: " << value << std::endl;
    return value == 43 ? 0 : 1;
}
"#;

fn has_libcxx() -> bool {
    sysroot_location()
        .join("lib/wasm32-wasixv2/libc++.a")
        .exists()
}

#[test]
fn compile_and_link_cxx_for_wasixv2() {
    if !toolchain_available() {
        return;
    }
    if !has_libcxx() {
        eprintln!("skipping: the sysroot has no libc++");
        return;
    }

    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("hello.cpp"), CXX_PROGRAM).unwrap();

    // One step, and a separate compile and link as build systems do.
    let mut command = tool(dir, "wasix++");
    command.args([
        "-sTARGET=wasm32-wasixv2",
        "-O1",
        "hello.cpp",
        "-o",
        "a.wasm",
    ]);
    run(command);
    let mut command = tool(dir, "wasix++");
    command.args([
        "--target=wasm32-wasixv2",
        "-c",
        "hello.cpp",
        "-o",
        "hello.o",
    ]);
    run(command);
    let mut command = tool(dir, "wasix++");
    command.args(["--target=wasm32-wasixv2", "hello.o", "-o", "b.wasm"]);
    run(command);

    for wasm in ["a.wasm", "b.wasm"] {
        let bytes = std::fs::read(dir.join(wasm)).unwrap();
        for (module, name) in imports(&bytes) {
            assert!(
                (module == "env" && name == "memory") || module == "wasix_v2",
                "{wasm} has an unexpected import {module}.{name}"
            );
        }
    }
}

#[test]
fn cxx_link_without_libcxx_fails_clearly() {
    if !toolchain_available() {
        return;
    }
    if has_libcxx() {
        eprintln!("skipping: the sysroot has libc++");
        return;
    }

    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(
        dir.join("plain.cpp"),
        "extern \"C\" int plain(int x) { return x + 1; }\n",
    )
    .unwrap();

    // Compiling C++ that needs no C++ library is left to clang...
    let mut command = tool(dir, "wasix++");
    command.args([
        "--target=wasm32-wasixv2",
        "-c",
        "plain.cpp",
        "-o",
        "plain.o",
    ]);
    run(command);

    // ...but linking C++ needs libc++, which this sysroot does not have.
    let mut command = tool(dir, "wasix++");
    command.args(["--target=wasm32-wasixv2", "plain.cpp", "-o", "plain.wasm"]);
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("has no libc++"), "{stderr}");
}

const PLUGIN_HOST: &str = r#"
#include <dlfcn.h>
#include <stdio.h>

int main(int argc, char **argv, char **envp) {
    (void)argc, (void)envp;
    void *plugin = dlopen(argv[1], RTLD_NOW);
    if (!plugin) {
        puts(dlerror());
        return 1;
    }
    int (*greet)(void) = (int (*)(void))dlsym(plugin, "greet");
    return greet ? greet() : 1;
}
"#;

const PLUGIN: &str = r#"
#include <stdio.h>

#ifdef __cplusplus
#include <iostream>
#include <stdexcept>

extern "C" int greet(void) {
    try {
        throw std::runtime_error("hello from a wasixv2 C++ side module");
    } catch (const std::exception &error) {
        std::cout << error.what() << std::endl;
    }
    return 0;
}
#else
int greet(void) { return puts("hello from a wasixv2 side module") < 0; }
#endif
"#;

/// Links a main program and a side module with `compiler`; the exports of the
/// main program, and the names that the side module imports from it. None if
/// there is no sysroot for it.
fn link_plugin(compiler: &str, library: &str) -> Option<(Vec<String>, Vec<String>)> {
    if !toolchain_available() {
        return None;
    }
    // The PIC configuration has its own sysroot, next to the default one.
    let sysroot = sysroot_location().with_file_name("sysroot-wasixv2-ehpic");
    let library = sysroot.join("lib/wasm32-wasixv2").join(library);
    if !library.exists() {
        eprintln!("skipping: {} does not exist", library.display());
        return None;
    }

    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("main.c"), PLUGIN_HOST).unwrap();
    std::fs::write(dir.join("plugin.c"), PLUGIN).unwrap();
    for args in [
        ["-pie", "main.c", "-o", "main.wasm"],
        ["-shared", "plugin.c", "-o", "plugin.so"],
    ] {
        let mut command = tool(dir, compiler);
        command.env("WASIXCC_SYSROOT", &sysroot);
        command.arg("-sTARGET=wasm32-wasixv2").args(args);
        run(command);
    }

    let main = exports(&std::fs::read(dir.join("main.wasm")).unwrap());
    let plugin = std::fs::read(dir.join("plugin.so")).unwrap();
    assert!(exports(&plugin).iter().any(|name| name == "greet"));
    // The side module has no libc, so it makes no syscalls of its own. What it
    // imports from env, the host provides or the main program has to.
    let host = [
        "memory",
        "__indirect_function_table",
        "__stack_pointer",
        "__memory_base",
        "__table_base",
        "__tls_base",
        "__cpp_exception",
        "__c_longjmp",
    ];
    let mut symbols = Vec::new();
    for (module, name) in imports(&plugin) {
        assert_ne!(module, "wasix_v2", "the side module imports {name}");
        if !host.contains(&name.as_str()) && name != "greet" {
            symbols.push(name);
        }
    }
    Some((main, symbols))
}

#[test]
fn compile_and_link_side_module_for_wasixv2() {
    let Some((main, symbols)) = link_plugin("wasixcc", "libc.a") else {
        return;
    };
    assert!(symbols.iter().any(|name| name == "puts"), "{symbols:?}");
    // Libc's public symbols, used by the program or not, but no private ones.
    for name in ["puts", "qsort", "stdout"] {
        assert!(main.iter().any(|n| n == name), "main has no {name}");
    }
    for name in ["__lock", "__stdio_write", "__libc"] {
        assert!(!main.iter().any(|n| n == name), "main exports {name}");
    }
}

#[test]
fn compile_and_link_cxx_side_module_for_wasixv2() {
    let Some((main, symbols)) = link_plugin("wasix++", "libc++.a") else {
        return;
    };
    assert!(
        symbols.iter().any(|name| name == "__cxa_throw"),
        "{symbols:?}"
    );
    // The main program uses no C++ library, but has it for the side module.
    for name in &symbols {
        assert!(main.contains(name), "main has no {name}");
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> u8 {
        let (first, rest) = self.0.split_first().expect("truncated module");
        self.0 = rest;
        *first
    }

    fn bytes(&mut self, len: usize) -> &'a [u8] {
        let (head, rest) = self.0.split_at(len);
        self.0 = rest;
        head
    }

    fn leb(&mut self) -> u64 {
        let (mut value, mut shift) = (0u64, 0);
        loop {
            let byte = self.byte();
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }

    fn name(&mut self) -> String {
        let len = self.leb() as usize;
        String::from_utf8(self.bytes(len).to_vec()).unwrap()
    }

    fn limits(&mut self) {
        let flags = self.byte();
        self.leb();
        if flags & 1 != 0 {
            self.leb();
        }
    }
}

/// The section with the given id of a wasm module; empty if it has none.
fn section(module: &[u8], wanted: u8) -> Reader<'_> {
    let mut reader = Reader(module);
    assert_eq!(reader.bytes(8), b"\0asm\x01\0\0\0", "not a wasm module");
    while !reader.0.is_empty() {
        let id = reader.byte();
        let len = reader.leb() as usize;
        let section = Reader(reader.bytes(len));
        if id == wanted {
            return section;
        }
    }
    Reader(&[0])
}

/// The names of a wasm module's exports.
fn exports(module: &[u8]) -> Vec<String> {
    let mut section = section(module, 7);
    (0..section.leb())
        .map(|_| {
            let name = section.name();
            section.byte();
            section.leb();
            name
        })
        .collect()
}

/// The (module, name) pairs of a wasm module's imports.
fn imports(module: &[u8]) -> Vec<(String, String)> {
    let mut section = section(module, 2);
    let mut imports = Vec::new();
    for _ in 0..section.leb() {
        let module = section.name();
        let name = section.name();
        match section.byte() {
            // function: type index
            0 => {
                section.leb();
            }
            // table: reference type, limits
            1 => {
                section.byte();
                section.limits();
            }
            // memory: limits
            2 => section.limits(),
            // global: value type, mutability
            3 => {
                section.byte();
                section.byte();
            }
            // tag: attribute, type index
            4 => {
                section.byte();
                section.leb();
            }
            kind => panic!("unknown import kind {kind}"),
        }
        imports.push((module, name));
    }
    imports
}
