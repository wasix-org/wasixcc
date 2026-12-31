# wasixcc - The C/C++ compiler for the WASIX platform

`wasixcc` is a clang wrapper designed to simplify compilation for the WASIX platform.
It provides a convenient interface to configure and invoke the LLVM toolchain with appropriate
flags for the WASIX platform.

## Features

- Easy configuration of WASIX compilation parameters
- Automatic sysroot management
- Support for both C and C++ compilation
- Flexible flag management for compiler and linker
- Integration with wasm-opt for optimization
- Support for various module types
  - Static, dynamic, shared libraries
  - Exception handling, asyncify

## Installation

```sh
curl -fsSL https://wasix.cc | sh
```

The installer will install wasixcc and its dependencies to `~/.wasixcc`

<details>
  <summary>Other installation options</summary>
  
  _If you don't use the installer (or the github action)_

- From [crates.io](https://crates.io/crates/wasixcc) (macOS, Linux)

  ```sh
  cargo install wasixcc
  # Install executables
  sudo wasixccenv install-executables /usr/local/bin
  # Download the latest LLVM toolchain, WASIX sysroot, and wasm-opt
  wasixccenv download-all
  ```

- [Cargo binstall](https://crates.io/crates/cargo-binstall)</a>

  ```sh
  cargo binstall wasixcc
  # Install executables
  sudo wasixccenv install-executables /usr/local/bin
  # Download the latest LLVM toolchain, WASIX sysroot, and wasm-opt
  wasixccenv download-all
  ```

- Directly from the [git repo](https://github.com/wasix-org/wasixcc)

  ```sh
  git clone https://github.com/wasix-org/wasixcc
  cd wasixcc
  cargo build -r
  # Install executables
  sudo ./target/release/wasixccenv install-executables /usr/local/bin
  # Download the latest LLVM toolchain, WASIX sysroot, and wasm-opt
  wasixccenv download-all
  ```

</details>

### GitHub Actions

To use `wasixcc` in your GitHub Action use the following snippet

```yaml
- name: Install wasixcc
  uses: wasix-org/wasixcc@main
```

This will setup wasixcc and all dependencies in less than 10 seconds.

To set up [WASIX v2](#wasix-v2-preview) instead, pass `target: wasm32-wasixv2`.
This installs the v2 LLVM and sysroot and sets `WASIXCC_TARGET=wasm32-wasixv2`
for the following steps.

## Usage

Environment management commands are available from the `wasixccenv` binary.
Run `wasixccenv --help` for comprehensive usage instructions.

To use the compiler toolchain, first run `wasixccenv install-executables` and
then run the correct tool (`wasixcc`, `wasixar`, etc.).

### Common `wasixccenv` Options

| Option                       | Description                                                        |
| ---------------------------- | ------------------------------------------------------------------ |
| `-h`, `--help`               | Print help message                                                 |
| `-v`, `--version`            | Print version information                                          |
| `install-executables <PATH>` | Install executables to specified path                              |
| `download-sysroot <TAG>`     | Download and install WASIX libc sysroot ('latest' or specific tag) |
| `download-llvm <TAG>`        | Download and install LLVM toolchain ('latest' or specific tag)     |
| `download-all`               | Download and install the latest sysroot and LLVM toolchain         |
| `print-sysroot`              | Print current sysroot location                                     |
| `-s[CONFIG]=[VALUE]`         | Set configuration values (see below)                               |

### `wasixcc` Configuration Options

Configuration can be set via command line (`-s` flag) or environment variables (`WASIXCC_` prefix).
You can run `wasixccenv help-config` to see detailed explanation of each flag and what it does. A
summary is provided here for reference:

| Option                          | Description                                                                                    |
| ------------------------------- | ---------------------------------------------------------------------------------------------- |
| `TARGET`                        | Platform to build for: `wasm32-wasi` (WASIX v1, default) or `wasm32-wasixv2` (see [WASIX v2](#wasix-v2-preview)) |
| `SYSROOT`                       | Set the sysroot location - not recommended, use SYSROOT_PREFIX instead where possible          |
| `SYSROOT_PREFIX`                | Set the sysroot prefix directory                                                               |
| `LLVM_LOCATION`                 | Set location of LLVM binaries                                                                  |
| `BINARYEN_LOCATION`             | Set location of wasm-opt                                                                       |
| `COMPILER_FLAGS`                | Extra compiler flags (colon-separated)                                                         |
| `COMPILER_POST_FLAGS`           | Extra compiler flags (after command line args)                                                 |
| `COMPILER_FLAGS_C`              | C-specific compiler flags                                                                      |
| `COMPILER_POST_FLAGS_C`         | C-specific post compiler flags                                                                 |
| `COMPILER_FLAGS_CXX`            | C++-specific compiler flags                                                                    |
| `COMPILER_POST_FLAGS_CXX`       | C++-specific post compiler flags                                                               |
| `LINKER_FLAGS`                  | Extra linker flags                                                                             |
| `INCLUDE_CPP_SYMBOLS`           | Whether to also link libc++, libc++abi and libunwind into C binaries                           |
| `RUN_WASM_OPT`                  | Whether to run wasm-opt                                                                        |
| `WASM_OPT_FLAGS`                | Extra wasm-opt flags                                                                           |
| `WASM_OPT_SUPPRESS_DEFAULT`     | Suppress default wasm-opt flags                                                                |
| `WASM_OPT_PRESERVE_UNOPTIMIZED` | Whether to preserve the unoptimized binary in a temp directory                                 |
| `MODULE_KIND`                   | Module type (static-main, dynamic-main, shared-library, object-file)                           |
| `WASM_EXCEPTIONS`               | Enable WASM exception handling. (yes, no, legacy, exnref)                                              |
| `PIC`                           | Enable position-independent code                                                               |
| `LINK_SYMBOLIC`                 | Link side modules with -Bsymbolic (default: yes for v1, `-Bsymbolic-non-weak` for v2)            |
| `GENERATE_SHELL_SCRIPT`         | Generate a shell script for running the resulting WASM binary as if it was a native executable |
| `SHELL_SCRIPT_WASMER_ARGS`      | Specify wasmer args for running the WASM binary in the shell script                            |
| `DISCARD_UNSUPPORTED_FLAGS`     | Some flags that you would use with native tools don't work when targeting WASIX. Discard them. |
| `AUTOCONF_WORKAROUNDS`          | Attempt to detect autoconf tests and make them work as intended.                               |
| `PURE`                          | Pass arguments through to clang/clang++/wasm-ld unchanged; only `TARGET` and `LLVM_LOCATION` apply |

### Environment Variables

All configuration options can be set via environment variables by prefixing them with `WASIXCC_`:

```bash
export WASIXCC_SYSROOT=/custom/sysroot
export WASIXCC_COMPILER_FLAGS="-O2"
wasixcc program.c -o program.wasm
```

This is useful when `wasixcc` is integrated into build systems where you don't control the CLI invocation
directly, such as when running through CMake.

## Examples

1. Compile a simple C program:

   ```bash
   wasixcc hello.c -o hello.wasm
   ```

2. Compile a simple C++ program:

   ```bash
   wasix++ hello.cpp -o program.wasm
   ```

3. Compile with custom sysroot:

   ```bash
   wasixcc -sSYSROOT=/path/to/sysroot program.c -o program.wasm
   ```

4. Compile with custom flags:
   ```bash
   export WASIXCC_COMPILER_FLAGS="-O3"
   # ... a lot of other code ...
   wasixcc app.c -o app.wasm
   ```

## Build configurations

`wasixcc` supports 3 primary build configurations. The configurations are mainly
differentiated based on where they can run and what language features they support,
and how `setjmp`/`longjmp` is handled.

- The default configuration; this configuration can run anywhere, but [relies on
  `asyncify`](https://github.com/WebAssembly/binaryen/blob/main/src/passes/Asyncify.cpp)
  for `setjmp`/`longjmp` support. `asyncify` has considerable performance
  implications, and should be avoided where possible.
  Support for C++ exceptions in this configuration has not been tested, and
  it is likely to be broken.

- The EH configuration uses the [WASM Exception Handling Proposal](https://github.com/WebAssembly/exception-handling/blob/main/proposals/exception-handling/Exceptions.md)
  to support `setjmp`/`longjmp`. This configuration can only run on EH-enabled
  WASM runtimes, including Wasmer's LLVM backend and browsers. However, it is
  considerably faster than the default configuration due to avoiding `asyncify`.
  C++ exceptions are also fully supported in this mode.

  To enable this mode, run `wasixcc` with `-sWASM_EXCEPTIIONS=yes`.

- The EH+PIC configuration uses the EH proposal similarly to the EH configuration,
  but also enables [Position-Independent Code](https://en.wikipedia.org/wiki/Position-independent_code).
  In the WASM world, PIC is only useful for dynamic linking scenarios, so you should
  avoid this configuration unless you require support for `dlopen`/`dlsym`.

  To enable this mode, run `wasixcc` with `-sWASM_EXCEPTIONS=yes -sPIC=yes`.

### Dynamic linking

If you need support for dynamic linking, you need to use the EH+PIC configuration
for the main module and all side modules. The usual clang flags work here; just
passing `-shared` will give you a DL side module, a.k.a. a
dynamically-linked library.

However, there is one caveat: native binaries generally link against libc
dynamically at runtime, with libc being provided by the OS. Since there is
no concept of an OS in wasm, the approach is slightly different; the main
module is expected to embed _all_ `libc`/`libc++` symbols and make them available
to side modules.

To enable this behavior in `wasixcc`, you may need to explicitly set the module
kind to dynamic-main by passing `-sMODULE_KIND=dynamic-main`.

## WASIX v2 (preview)

`wasixcc` can also build for WASIX v2 (`wasm32-wasixv2`), which pairs the
libc2 sysroot (musl, exposing the Linux syscall ABI) with the 22.x line of the
[WASIX LLVM fork](https://github.com/wasix-org/llvm-project). v1 stays the
default and is unaffected.

**v2 cannot be used outside the WASIX project yet**: neither toolchain release
is published, and the libc2 repository is not public.

Select v2 with the `TARGET` setting, or by passing `--target=wasm32-wasixv2`
to the compiler (other `--target` values are still ignored):

```sh
# Download the v2 LLVM (to ~/.wasixcc/llvm-wasixv2) and sysroot
# (to ~/.wasixcc/sysroot/sysroot-wasixv2). v1's LLVM is left alone.
wasixccenv -sTARGET=wasm32-wasixv2 download-all

wasixcc -sTARGET=wasm32-wasixv2 hello.c -o hello.wasm
# or
export WASIXCC_TARGET=wasm32-wasixv2
wasixcc hello.c -o hello.wasm
```

v2 downloads are pinned to the releases this version of `wasixcc` was tested
with, rather than `latest`. Until those releases are published, point
`wasixcc` at local builds with `-sLLVM_LOCATION=<llvm install dir>` and
`-sSYSROOT_PREFIX=<dir>`, the directory that contains `sysroot-wasixv2` and the
sysroots of the other configurations below (built with libc2's
`wasixv2/build-sysroot.sh -o <dir>`). `SYSROOT` names one sysroot for all
configurations instead.

`wasixcc` refuses a sysroot of another ABI version or build configuration, going
by the `import_module` and `config` in its `share/wasixv2/build-info.json`.
Programs would link with it, but not load or not work.

`PURE=yes` turns `wasixcc`, `wasix++` and `wasixld` into plain
`clang`, `clang++` and `wasm-ld` from the LLVM that `TARGET` and
`LLVM_LOCATION` select: arguments pass through unchanged, with no
sysroot, extra flags or wasm-opt. libc2 builds itself this way, as
`CC=wasixcc AR=wasixar RANLIB=wasixranlib` with
`WASIXCC_TARGET=wasm32-wasixv2 WASIXCC_PURE=yes`, so that the libc and
the programs built against it use the same toolchain.

The resulting module imports its memory as `env.memory` and everything else
from the `wasix_v2` module. Exception handling (exnref) and `setjmp`/`longjmp`
are enabled by default, including with `-fno-exceptions`.

`WASM_EXCEPTIONS=no` selects v2's asyncify configuration instead, which
programs that call `fork` need: wasm exception handling is off
(`-fno-exceptions -mno-exception-handling`), the sysroot is
`<SYSROOT_PREFIX>/sysroot-wasixv2-asyncify` (libc2's
`make wasixv2-sysroot-asyncify`), and `wasm-opt --asyncify` instruments the
code that can reach the imports that unwind the stack (`clone`, `clone3`,
`stack_save`). `setjmp`/`longjmp` then go through asyncify as
well. `download-sysroot` does not fetch that sysroot yet.

Programs get an 8 MiB stack, as with v1; override it with
`-Wl,-z,stack-size=<bytes>`.

C++ programs build with `wasix++`, which links libc++ and libc++abi from the
sysroot (libc2 builds them into both sysroots; an older, C-only sysroot gives
an error instead). In the default configuration C++ exceptions are wasm
exceptions (exnref). The asyncify configuration has no C++ exceptions, as
asyncify cannot instrument wasm exception handling: code is compiled with
`-fno-exceptions`, so `throw` and `try` do not compile, and where libc++ would
throw (`std::bad_alloc`, `std::vector::at`, ...) the program aborts.

### Dynamic linking (v2)

`-pie` builds a main program that can load side modules with `dlopen`, and
`-shared` builds a side module. `MODULE_KIND=dynamic-main|shared-library` and
`PIC=yes` do the same. Both use a third sysroot,
`<SYSROOT_PREFIX>/sysroot-wasixv2-ehpic`, which `download-sysroot` does not fetch
yet; build it with libc2's `wasixv2/build-sysroot.sh --config ehpic`.

A process has one libc and one libc++, those of the main program. A dynamic main
program contains the whole libc, and a side module never links the sysroot's libc or
C++ runtime, not even with `-lc` or `-lstdc++`, which some build systems add: a second
libc has its own heap, streams and `errno`, which crashes. The compiler's helper
functions, for `long double` or `__int128`, have no state, and each side module links
those that it uses.

A main program exports, for side modules to bind to by name:

- libc's public symbols, and with `wasix++` those of libc++, libc++abi and libunwind;
- the type information of its C++ classes;
- what the side modules on its link command line need. Linking fails if that is hidden, for
  example a private function of libc;
- **with `-rdynamic`** (or `-Wl,--export-dynamic`), all of its symbols that have default
  visibility.

So as on Linux, link a program with `-rdynamic` if the modules that it opens with
`dlopen` use its own functions or variables. **Python is such a program: without
`-rdynamic` no extension module loads**, because they all use Python's C API. Its build
does not pass the flag for unknown platforms (`LINKFORSHARED` is empty).

If a side module and other modules define the same symbol, the side module uses its own
one, so that a plugin and the program can contain different versions of one library, for
example of OpenSSL. This is the default of v1 too. Two kinds of symbols are shared:

- Weak symbols, which C++ inline functions, templates and type information are. The
  main program's definition is used if it exports one, then that of modules loaded with
  `RTLD_GLOBAL`, then the module's own. A C++ class that the main program and a side
  module define is therefore one type, and exceptions of it are caught by type.
- The names of libc and the C++ runtime, for which the main program's definition is used.

**A side module must not contain a copy of libc in any form, nor define functions of libc
or the C++ runtime itself, such as `malloc` or `operator new`.** Calls go to the main
program's, except where the compiler has inlined the module's own: with `-O2` within a
file, and with `-flto` within the whole module. As on Linux with Clang, memory of one
allocator then reaches the other, and the program crashes. `wasixcc` therefore refuses to
link a side module that defines `malloc`, `free`, `calloc`, `realloc`, `aligned_alloc`,
`memalign` or `posix_memalign`, and warns about `operator new` and `delete`. Give the
allocator other names. If no other module and no function of libc sees its memory, it can
also be static or hidden.

Differences from Linux:

- A side module on the main program's link command line also uses its own symbols. On
  Linux, it uses the main program's, as every side module does with `-rdynamic`.
- Two modules loaded with `RTLD_LOCAL` (the default of `dlopen`) do not share a C++ class
  that the main program lacks: an exception of it from the other module only reaches
  `catch (...)`, and `dynamic_cast` fails. libstdc++ on Linux compares types by name.

These are the linker options `-Bsymbolic-non-weak` and `--export-dynamic-symbol-list`,
the latter with the names in the sysroot's archives. `LINK_SYMBOLIC=yes` links side
modules with `-Bsymbolic` instead, so that weak variables and type information are their
own as well, and `LINK_SYMBOLIC=no` with neither, so that other modules' symbols come
first, except for direct calls. `-Wl,-Bsymbolic-functions` only has an effect with
`LINK_SYMBOLIC=no`, as functions are bound otherwise. `-fvisibility=hidden` keeps all
symbols of a side module to itself except for those that are marked. A class that is
hidden or linked with `-Bsymbolic` is not the same type as the main program's.

A C++ main program (`wasix++`) also contains all of libc++ and libc++abi for its
side modules. Build a C main program with `INCLUDE_CPP_SYMBOLS=yes` if it loads
C++ side modules; Python needs it for extension modules written in C++, which
otherwise fail to load with a missing symbol such as `_ZdlPvm`.

The asyncify configuration has no dynamic linking.

### Not supported (v2)

These fail with an error instead of producing broken output: `PIC` together with
`WASM_EXCEPTIONS=no`, `WASM_EXCEPTIONS=legacy`, `GENERATE_SHELL_SCRIPT` and
`-fopenmp`.

## Integration with build systems

`wasixcc` can be integrated into different build systems to adapt existing
software to the WASIX platform.

### GNU Autotools

To use `wasixcc` with Autotools, simply replace the default LLVM tools with the
`wasixcc` equivalent.

`wasixcc` runs `wasm-opt` to generate working output modules by default, but this
can break compilation tests, so it is recommended to disable `wasm-opt` during
configuration:

```bash
# Set up wasixcc's settings
export WASIXCC_XXX=YYY

# Replace default tools with wasixcc equivalents
export \
  CC=wasixcc \
  CXX=wasix++ \
  LD=wasixld \
  AR=wasixar \
  NM=wasixnm \
  RANLIB=wasixranlib \

# The way configure detects functions is not compatible with wasm.
# Enable detection and automatic workarounds for that.
WASIXCC_AUTOCONF_WORKAROUNDS=yes ./configure ...

make ...
```

### CMake

To use `wasixcc` with CMake, you can use the
[toolchain file in this repository](./wasix-toolchain.cmake):

```bash
# First, set up wasixcc settings for the build. This is important
# because the build settings influence the sysroot location.
export WASIXCC_XXX=YYY

# wasix-toolchain.cmake references this variable
export WASIX_SYSROOT=$(wasixccenv print-sysroot)

# Disable wasm-opt during configuration...
WASIXCC_RUN_WASM_OPT=no \
  cmake ... -DCMAKE_TOOLCHAIN_FILE=wasix-toolchain.cmake

# ... but make sure to enable it again during the build
cmake --build ...
```

For WASIX v2, use [wasixv2-toolchain.cmake](./wasixv2-toolchain.cmake)
instead. It selects v2 through `CMAKE_<LANG>_COMPILER_TARGET` and finds the v2
sysroot itself (via `wasixccenv -sTARGET=wasm32-wasixv2 print-sysroot`, unless
`WASIX_SYSROOT` is set). With Autotools, export `WASIXCC_TARGET=wasm32-wasixv2`.

### Programs with plugins (v2)

A v2 program that loads side modules needs `-pie` or `WASIXCC_PIC=yes`, and `-rdynamic`
if they use its symbols (see [Dynamic linking (v2)](#dynamic-linking-v2)). Export
`WASIXCC_PIC=yes` for the configuration and the build, and add `-rdynamic` like this:

| Build system | How |
| --- | --- |
| CMake | `set_target_properties(<program> PROPERTIES ENABLE_EXPORTS ON)`, with the v2 toolchain file. Build the plugins with `add_library(<plugin> MODULE ...)` |
| Meson | `executable(..., export_dynamic: true)`, and `shared_module()` for the plugins |
| Autotools, make | Add `-rdynamic` to `LDFLAGS`; it has no effect on side modules and static programs. For CPython, set `LINKFORSHARED=-rdynamic` when running `make` |

## Contributing

Contributions are welcome! Please feel free to open a PR if there's something you feel can be improved.

### Building from source

```sh
make build          # cargo build --release --locked
make test           # cargo test --locked
make fmt            # cargo fmt --check
```

`wasixcc` is also published to the Wasmer registry as `wasmer/wasixcc`, a
`wasm32-wasmer-wasi` module that runs inside Wasmer alongside `wasmer/clang`.
That build resolves its dependencies through the WASIX overlay registry, which
serves `X.Y.Z+wasix.N` forks of the crates that need patching to link for
WASIX:

```sh
make wasix          # build the module (needs cargo-wasix)
make wasix-test     # run the test suite as a WASIX module (needs wasmer)
make wasix-update   # re-resolve and refresh Cargo.wasix.lock
make wasix-package  # build and stage the module for `wasmer publish`
```

The overlay config lives in `wasix/registry.toml` and is passed explicitly with
`cargo --config`. **Never place it at `.cargo/config.toml`, and never commit
such a file.** Cargo auto-discovers that path for every invocation, so the
overlay would apply to native builds too, and source replacement records the
*replaced* source id — leaving `Cargo.lock` pinning `+wasix.N` versions that
claim to come from crates.io and don't exist there. That breaks
`cargo install --locked wasixcc` and `cargo vendor` for everyone downstream
(see issue #72). `Cargo.lock` is the crates.io resolution; the WASIX build
keeps its own in `Cargo.wasix.lock`, and `make wasix` swaps between them.

The download stack (`wasixccenv download-*` / `aio-install`) sits behind the
default-on `download` feature. The WASIX build turns it off — inside the
Wasmer package, clang and the sysroot come from `wasmer/clang`, so there is
nothing to download and no reason to link a TLS stack.
