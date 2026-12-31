//! End-to-end tests for `TARGET=wasm32-wasixv2`: compile and link C and C++
//! programs with the real toolchain and check the modules' imports.
//!
//! It needs the v2 LLVM fork and the v2 sysroot, found the same way wasixcc
//! finds them (`WASIXCC_LLVM_LOCATION` or `~/.wasixcc/llvm-wasixv2`,
//! `WASIXCC_SYSROOT` or `~/.wasixcc/sysroot/sysroot-wasixv2`). Without them the
//! test is skipped, unless `WASIXCC_TEST_WASIXV2_REQUIRED=1`. The side module and
//! asyncify tests also need `sysroot-wasixv2-ehpic` and `sysroot-wasixv2-asyncify`
//! next to that sysroot, and are always skipped without: no release has them yet.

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

int main_only(void) { return 0; }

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
#include <setjmp.h>
#include <stdio.h>

#ifdef __cplusplus
extern "C" int private_helper(int n);
#endif

/* long double, 128-bit integers and setjmp, which the compiler lowers to calls of
 * its helper functions, libc and a shared exception tag. */
int private_helper(int n) {
    static jmp_buf env;
    volatile long double third = (long double)n / 3;
    volatile __int128 product = (__int128)n * n;
    if (setjmp(env) == 0)
        longjmp(env, 1);
    return third < 0 || (product * product) >> 64 != 0;
}

#ifdef __cplusplus
#include <iostream>
#include <stdexcept>

extern "C" __attribute__((visibility("default"))) int greet(void) {
    try {
        throw std::runtime_error("hello from a wasixv2 C++ side module");
    } catch (const std::exception &error) {
        std::cout << error.what() << std::endl;
    }
    return private_helper(3);
}
#else
__attribute__((visibility("default"))) int greet(void) {
    puts("hello from a wasixv2 side module");
    return private_helper(3);
}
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
        &["-pie", "main.c", "-o", "main.wasm"][..],
        &[
            "-shared",
            "-fvisibility=hidden",
            "plugin.c",
            "-o",
            "plugin.so",
        ],
    ] {
        let mut command = tool(dir, compiler);
        command.env("WASIXCC_SYSROOT", &sysroot);
        command.arg("-sTARGET=wasm32-wasixv2").args(args);
        run(command);
    }

    let main = exports(&std::fs::read(dir.join("main.wasm")).unwrap());
    let plugin = std::fs::read(dir.join("plugin.so")).unwrap();
    let plugin_exports = exports(&plugin);
    assert!(plugin_exports.iter().any(|name| name == "greet"));
    assert!(!plugin_exports.iter().any(|name| name == "private_helper"));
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
    let imports = imports(&plugin);
    // Shared with the main program, or the side module could not catch it.
    assert!(imports.iter().any(|(_, name)| name == "__c_longjmp"));
    for (module, name) in imports {
        assert_ne!(module, "wasix_v2", "the side module imports {name}");
        if !host.contains(&name.as_str()) && name != "greet" {
            assert!(main.contains(&name), "main has no {name}");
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
    // The main program uses no C++ library, but has it for the side module.
    let Some((_, symbols)) = link_plugin("wasix++", "libc++.a") else {
        return;
    };
    assert!(
        symbols.iter().any(|name| name == "__cxa_throw"),
        "{symbols:?}"
    );
}

const SYMBOLS: &str = r#"
#include <stdlib.h>
#include <string.h>

int state;
static int helper(void) { return 1; }
int public_helper(void) { return helper(); }
__attribute__((weak)) int weak_state;
__attribute__((weak)) int weak_helper(void) { return weak_state; }
/* A name that libc has too. */
int getopt(int argc, char *const argv[], const char *options) { return 0; }
/* Another one, but libc has it only as a fallback. */
int main(int argc, char **argv) { return argc; }

int greet(void) {
    int (*volatile pointer)(void) = public_helper;
    char *copy = strdup("copy");
    state += pointer() + weak_helper() + getopt(0, NULL, "");
    free(copy);
    return state != 1 || main(0, NULL);
}
"#;

const OWN_ALLOCATOR: &str = r#"
#include <stddef.h>

#ifndef ATTRIBUTE
#define ATTRIBUTE
#endif

static char heap[4096];
static size_t used;
ATTRIBUTE void *malloc(size_t size) { return heap + (used += size); }
ATTRIBUTE void free(void *pointer) {}
void *side_malloc(size_t size) { return malloc(size); }
void side_free(void *pointer) { free(pointer); }
"#;

/// The sysroot has an empty library of this name.
#[test]
fn own_library_comes_before_the_sysroots() {
    if !toolchain_available() {
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("own.c"), "int own(void) { return 0; }\n").unwrap();
    std::fs::write(
        dir.join("main.c"),
        "int own(void);\nint main(void) { return own(); }\n",
    )
    .unwrap();
    for (name, args) in [
        ("wasixcc", "-sTARGET=wasm32-wasixv2 -c own.c"),
        ("wasixar", "-sTARGET=wasm32-wasixv2 rcs libutil.a own.o"),
        ("wasixcc", "-sTARGET=wasm32-wasixv2 main.c -L. -lutil"),
        ("wasixcc", "-sTARGET=wasm32-wasixv2 main.c -L . -lutil"),
    ] {
        let mut command = tool(dir, name);
        command.args(args.split(' '));
        run(command);
    }
}

/// Libraries that build systems add must not give a side module a libc of its own, or
/// a main program a second one. The host decides about the symbols that it defines itself.
#[test]
fn side_module_symbols_for_wasixv2() {
    if !toolchain_available() {
        return;
    }
    let sysroot = sysroot_location().with_file_name("sysroot-wasixv2-ehpic");
    if !sysroot.join("lib/wasm32-wasixv2/libc++.a").exists() {
        eprintln!("skipping: no libc++ in {}", sysroot.display());
        return;
    }

    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("main.c"), PLUGIN_HOST).unwrap();
    std::fs::write(dir.join("side.c"), SYMBOLS).unwrap();
    for (compiler, args) in [
        ("wasixcc", "-pie main.c -lc -lm -o main.wasm"),
        ("wasix++", "-pie main.c -lstdc++ -lc -o main-cxx.wasm"),
        ("wasixcc", "-pie -rdynamic main.c -o main-all.wasm"),
        (
            "wasixcc",
            "-shared side.c -lc -l:libc.a -Wl,--library=c -lstdc++ -lm -Wl,-soname,x.so \
            -Wl,-u,public_helper -o side.so",
        ),
        ("wasixcc", "-sLINK_SYMBOLIC=yes -shared side.c -o own.so"),
    ] {
        let mut command = tool(dir, compiler);
        command.env("WASIXCC_SYSROOT", &sysroot);
        command.arg("-sTARGET=wasm32-wasixv2").args(args.split(' '));
        run(command);
    }

    let own_symbols = |file: &str| -> Vec<(String, String)> {
        let module = std::fs::read(dir.join(file)).unwrap();
        let exports = exports(&module);
        for name in ["malloc", "free", "__c_longjmp", "__cpp_exception"] {
            assert!(!exports.iter().any(|n| n == name), "{file} exports {name}");
        }
        let imports = imports(&module);
        assert!(imports.contains(&("env".into(), "strdup".into())));
        assert!(imports.iter().all(|(module, _)| module != "wasix_v2"));
        let mut own: Vec<_> = imports
            .into_iter()
            .filter(|(_, name)| exports.contains(name))
            .collect();
        own.sort();
        own
    };
    let pair = |module: &str, name: &str| (module.to_owned(), name.to_owned());
    assert_eq!(
        own_symbols("side.so"),
        [
            pair("GOT.func", "public_helper"),
            pair("GOT.mem", "state"),
            pair("GOT.mem", "weak_state"),
            pair("env", "weak_helper"),
        ]
    );
    assert_eq!(own_symbols("own.so"), [pair("env", "weak_helper")]);

    // The main programs export libc, and more only for -rdynamic.
    for (main, cxx, all) in [
        ("main.wasm", false, false),
        ("main-cxx.wasm", true, false),
        ("main-all.wasm", false, true),
    ] {
        let exports = exports(&std::fs::read(dir.join(main)).unwrap());
        for (name, expected) in [
            ("malloc", true),
            ("strdup", true),
            ("__c_longjmp", true),
            ("_Znwm", cxx),
            ("main_only", all),
            ("__main_argc_argv", all),
        ] {
            assert_eq!(
                exports.iter().any(|n| n == name),
                expected,
                "{main}: {name}"
            );
        }
    }
}

/// A side module with an allocator of its own works in part, so it is only worth a warning.
#[test]
fn own_allocators_in_side_modules_for_wasixv2() {
    if !toolchain_available() {
        return;
    }
    let sysroot = sysroot_location().with_file_name("sysroot-wasixv2-ehpic");
    if !sysroot.exists() {
        eprintln!("skipping: no sysroot at {}", sysroot.display());
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("malloc.c"), OWN_ALLOCATOR).unwrap();
    std::fs::write(
        dir.join("new.cc"),
        "void *operator new(decltype(sizeof 0)) { static char heap[64]; return heap; }\n",
    )
    .unwrap();
    let build = |args: &str| -> String {
        let mut command = tool(dir, "wasixcc");
        command.env("WASIXCC_SYSROOT", &sysroot);
        command.arg("-sTARGET=wasm32-wasixv2").args(args.split(' '));
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{stderr}");
        stderr
    };

    for options in ["-O0", "-O2", "-O2 -flto"] {
        let warning = build(&format!("-shared {options} malloc.c -o malloc.so"));
        assert!(
            warning.contains("warning: the side module malloc.so defines free, malloc itself"),
            "{warning}"
        );
        assert_eq!(
            &std::fs::read(dir.join("malloc.so")).unwrap()[..4],
            b"\0asm"
        );
        for private in [
            "-DATTRIBUTE=static",
            "-DATTRIBUTE=__attribute__((visibility(\"hidden\")))",
        ] {
            let quiet = build(&format!(
                "-shared {options} {private} malloc.c -o private.so"
            ));
            assert!(!quiet.contains("itself"), "{quiet}");
        }
    }
    let warning = build("-shared new.cc -o new.so");
    assert!(warning.contains("new.so defines operator new"), "{warning}");
    // The output can be a device.
    #[cfg(unix)]
    build("-shared malloc.c -o /dev/null");
}

/// A main program exports what the side modules that it is linked against need, also from an
/// archive, but not what is hidden, such as libc's private functions.
#[test]
fn exports_for_linked_side_modules_for_wasixv2() {
    if !toolchain_available() {
        return;
    }
    let sysroot = sysroot_location().with_file_name("sysroot-wasixv2-ehpic");
    if !sysroot.exists() {
        eprintln!("skipping: no sysroot at {}", sysroot.display());
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    for (name, contents) in [
        (
            "side.c",
            "int in_main(void); int in_archive(void); int hidden(void); extern int data; \
             void *__libc_malloc(unsigned long); int in_side(void) { return 1; } \
             int side(void) { return in_main() + in_archive() + hidden() + data + \
             (__libc_malloc(1) != 0); }",
        ),
        (
            "archive.c",
            "int in_archive(void) { return 1; } int beside_it(void) { return 1; }",
        ),
        (
            "main.c",
            "int side(void); int in_main(void) { return 1; } int data; int unused(void) \
             { return 1; } __attribute__((visibility(\"hidden\"))) int hidden(void) \
             { return 1; } int main(void) { return side() + hidden(); }",
        ),
    ] {
        std::fs::write(dir.join(name), contents).unwrap();
    }
    for (name, args) in [
        ("wasixcc", "-shared side.c -o libside.so"),
        ("wasixcc", "-fPIC -c archive.c"),
        ("wasixar", "rcs libarchive.a archive.o"),
        ("wasixcc", "-pie main.c -L. -lside -larchive -o main.wasm"),
        (
            "wasixcc",
            "-pie -O2 -flto main.c -L. -lside -larchive -o lto.wasm",
        ),
    ] {
        let mut command = tool(dir, name);
        command.env("WASIXCC_SYSROOT", &sysroot);
        command.arg("-sTARGET=wasm32-wasixv2").args(args.split(' '));
        run(command);
    }
    for file in ["main.wasm", "lto.wasm"] {
        let exports = exports(&std::fs::read(dir.join(file)).unwrap());
        for (name, exported) in [
            ("in_main", true),
            ("data", true),
            ("in_archive", true),
            ("malloc", true),
            ("beside_it", false),
            ("unused", false),
            ("hidden", false),
            ("in_side", false),
            ("__libc_malloc", false),
        ] {
            assert_eq!(
                exports.iter().any(|export| export == name),
                exported,
                "{file}: {name}"
            );
        }
    }
}

/// The program shares C++ data with a library on its command line. `-rdynamic` also takes what
/// the library needs from an archive.
#[test]
fn shared_data_with_linked_side_modules_for_wasixv2() {
    if !toolchain_available() {
        return;
    }
    let sysroot = sysroot_location().with_file_name("sysroot-wasixv2-ehpic");
    if !sysroot.join("lib/wasm32-wasixv2/libc++.a").exists() {
        eprintln!("skipping: no libc++ in {}", sysroot.display());
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    let header = "#include <string>\n\
        inline int &counter() { static int value = 1; return value; }\n\
        inline std::string text = std::string(\"text\");\n\
        inline int constant = 1;\n\
        extern \"C\" int side(); extern \"C\" int in_archive();\n";
    for (name, contents) in [
        ("shared.h", header),
        (
            "side.cc",
            "#include \"shared.h\"\nint side() \
             { return ++counter() + text.size() + constant + in_archive(); }",
        ),
        ("archive.cc", "extern \"C\" int in_archive() { return 1; }"),
        (
            "main.cc",
            "#include \"shared.h\"\nint main_only() { return 1; }\n\
             int main() { return side() + counter() + text.size() + constant; }",
        ),
    ] {
        std::fs::write(dir.join(name), contents).unwrap();
    }
    for (name, args) in [
        ("wasix++", "-shared side.cc -o libside.so"),
        ("wasix++", "-fPIC -c archive.cc"),
        ("wasixar", "rcs libarchive.a archive.o"),
        (
            "wasix++",
            "-pie main.cc -L. -lside -larchive -o default.wasm",
        ),
        (
            "wasix++",
            "-pie -O2 -flto main.cc -L. -lside -larchive -o lto.wasm",
        ),
        (
            "wasix++",
            "-pie -rdynamic main.cc -L. -lside -larchive -o all.wasm",
        ),
    ] {
        let mut command = tool(dir, name);
        command.env("WASIXCC_SYSROOT", &sysroot);
        command.arg("-sTARGET=wasm32-wasixv2").args(args.split(' '));
        run(command);
    }
    for file in ["default.wasm", "lto.wasm", "all.wasm"] {
        let exports = exports(&std::fs::read(dir.join(file)).unwrap());
        for (name, exported) in [
            ("_ZZ7countervE5value", true),
            ("text", true),
            ("_ZGV4text", true),
            ("in_archive", true),
            ("_Z9main_onlyv", file == "all.wasm"),
        ] {
            assert_eq!(
                exports.iter().any(|export| export == name),
                exported,
                "{file}: {name}"
            );
        }
    }
}

/// Compiled sources must not get between a linker option and its value, although that can look
/// like a library. The library can exist from an earlier build.
#[test]
fn library_name_as_option_value_for_wasixv2() {
    if !toolchain_available() {
        return;
    }
    let sysroot = sysroot_location().with_file_name("sysroot-wasixv2-ehpic");
    if !sysroot.exists() {
        eprintln!("skipping: no sysroot at {}", sysroot.display());
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    for name in ["a", "b", "c"] {
        let source = format!("int in_{name}(void) {{ return 1; }}\n");
        std::fs::write(dir.join(format!("{name}.c")), source).unwrap();
    }
    for args in [
        "-fPIC -c b.c",
        "-shared -Wl,-soname,libx.so a.c -o libx.so",
        "-shared -Wl,-soname,libx.so a.c b.o c.c -o libx.so",
        "-shared -Wl,-Map,libx.so.map a.c b.o c.c -o map.so",
        "-shared -Wl,-soname -Wl,libx.so a.c b.o c.c -o split.so",
        "-shared a.c -Xlinker -soname -Xlinker libx.so b.o c.c -o xlinker.so",
    ] {
        let mut command = tool(dir, "wasixcc");
        command.env("WASIXCC_SYSROOT", &sysroot);
        command.arg("-sTARGET=wasm32-wasixv2").args(args.split(' '));
        run(command);
    }
    for file in ["libx.so", "map.so", "split.so", "xlinker.so"] {
        let exports = exports(&std::fs::read(dir.join(file)).unwrap());
        for name in ["in_a", "in_b", "in_c"] {
            assert!(exports.iter().any(|n| n == name), "{file} has no {name}");
        }
    }
    assert!(dir.join("libx.so.map").exists());

    // An output that cannot be read back.
    #[cfg(unix)]
    {
        let mut command = tool(dir, "wasixcc");
        command.env("WASIXCC_SYSROOT", &sysroot);
        command.args("-sTARGET=wasm32-wasixv2 -shared a.c -o /dev/stdout".split(' '));
        let output = command.output().unwrap();
        assert!(output.status.success());
        assert!(exports(&output.stdout).iter().any(|name| name == "in_a"));
    }
}

/// LTO compiles in the linker, and `-r` runs another linker command: both have to
/// give the same kind of program as an ordinary build.
#[test]
fn lto_and_relocatable_links_for_wasixv2() {
    if !toolchain_available() {
        return;
    }
    let asyncify = sysroot_location().with_file_name("sysroot-wasixv2-asyncify");
    let mut configurations = vec![(sysroot_location(), "WASM_EXCEPTIONS=yes")];
    if asyncify.exists() {
        configurations.push((asyncify, "WASM_EXCEPTIONS=no"));
    } else {
        eprintln!("skipping asyncify: {} does not exist", asyncify.display());
    }

    for (sysroot, exceptions) in configurations {
        let dir = tempfile::TempDir::new().unwrap();
        let dir = dir.path();
        std::fs::write(dir.join("hello.c"), PROGRAM).unwrap();
        for args in [
            &["-O2", "-flto", "hello.c", "-o", "lto.wasm"][..],
            &["-c", "hello.c", "-o", "hello.o"],
            &["-r", "hello.o", "-o", "merged.o"],
            &["merged.o", "-o", "merged.wasm"],
            &["-r", "-nostdlib", "hello.c", "-o", "compiled.o"],
            &["compiled.o", "-o", "compiled.wasm"],
            &["-flto", "-c", "hello.c", "-o", "bitcode.o"],
            &["-Wl,-r", "bitcode.o", "-o", "native.o"],
            &["native.o", "-o", "native.wasm"],
        ] {
            let mut command = wasixcc(dir);
            command.env("WASIXCC_SYSROOT", &sysroot);
            command.args(["-sTARGET=wasm32-wasixv2", &format!("-s{exceptions}")]);
            command.args(args);
            run(command);
        }
        for wasm in ["lto.wasm", "merged.wasm", "compiled.wasm", "native.wasm"] {
            let bytes = std::fs::read(dir.join(wasm)).unwrap();
            assert!(exports(&bytes).iter().any(|name| name == "_start"));
            for (module, name) in imports(&bytes) {
                assert!(
                    (module == "env" && name == "memory") || module == "wasix_v2",
                    "{wasm} has an unexpected import {module}.{name}"
                );
            }
        }
    }
}

#[test]
fn sysroot_of_another_configuration_is_refused() {
    if !toolchain_available() {
        return;
    }
    let dir = tempfile::TempDir::new().unwrap();
    let dir = dir.path();
    std::fs::write(dir.join("hello.c"), PROGRAM).unwrap();
    let mut command = wasixcc(dir);
    command.env("WASIXCC_SYSROOT", sysroot_location());
    command.args(["-sTARGET=wasm32-wasixv2", "-sWASM_EXCEPTIONS=no", "hello.c"]);
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("build configuration `eh`"), "{stderr}");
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
