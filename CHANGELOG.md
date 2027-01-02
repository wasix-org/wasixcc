# Changelog

Releases before 0.5.0 are described on the
[releases page](https://github.com/wasix-org/wasixcc/releases).

## 0.5.0

### Breaking: builds for WASIX v2 by default

`wasixcc` now builds for WASIX v2 (`wasm32-wasixv2`) if you do not say otherwise. Before, it
built for WASIX v1 (`wasm32-wasi`).

- **Programs for WASIX v2 need Wasmer 8.0.0-alpha.2 or later.** It is a pre-release for Linux and
  macOS (Apple silicon), so install it by version:
  `curl https://get.wasmer.io -sSfL | sh -s v8.0.0-alpha.2`. There is no Windows build of it.
  Wasmer 7.6 and earlier cannot run these programs, and fail with
  `Error while importing "env"."memory": unknown import`.
- **To keep building for WASIX v1**, set `WASIXCC_TARGET=wasm32-wasi` in the environment, pass
  `-sTARGET=wasm32-wasi`, or use `target: wasm32-wasi` with the GitHub action. Builds for v1 work
  as in 0.4.7.
- **Objects and libraries for v1 and v2 cannot be mixed.** Rebuild all dependencies when you
  switch, in a clean build directory. The linker does not detect a mix, so there may be no
  error until the program misbehaves. The most common sign is `undefined symbol: errno`: an
  object or library is for v1.
- **Rust: `cargo-wasix` users need version 0.1.35 or later.** Rust programs are still for v1,
  and earlier versions can link C code for v2 into them without an error.
- **v2 has its own LLVM and sysroots.** The installer installs them next to those for v1. If you
  update in another way, run `wasixccenv download-all`.
- **Programs that call `fork` need `WASM_EXCEPTIONS=no`**, which has no C++ exceptions and no
  dynamic linking. `-fPIC` is accepted there and has no effect.
- **OpenMP** needs a libomp built for v2, which `wasixcc` does not provide, as for v1.

Also changed by the new default:

- **GitHub action:** `wasix-org/wasixcc@main` with the version `latest`, which is the default,
  sets up v2. With a `version` before v0.5.0, with `WASIXCC_TARGET=wasm32-wasi` in
  the environment, or if `sysroot-tag` or `llvm-tag` is set, it still sets up v1.
  Older versions of the action, such as `wasixcc@v0.4.7`, also install the latest `wasixcc`
  unless `version` is set.
- **CMake:** use `wasixv2-toolchain.cmake`. `wasix-toolchain.cmake` is for v1, and needs
  `WASIXCC_TARGET=wasm32-wasi` in the environment.
- **`--target`:** if `TARGET` is not set, a WASI triple such as `--target=wasm32-wasi` or
  `--target=wasm32-wasmer-wasi` now selects v1. It was ignored before.
- **The Wasmer package `wasmer/wasixcc` still builds for v1**, because the clang and sysroot it
  uses are for v1.

### Changed

- Scripts from `GENERATE_SHELL_SCRIPT` pass `--volume` to Wasmer instead of `--dir`, which is
  deprecated.
- `wasixar`, `wasixnm` and `wasixranlib` use the LLVM of the other target if only that is
  installed.

### Added

- WASIX v2: static programs, dynamic linking (`-pie`, `-shared`, `-rdynamic`) and programs that
  use `fork`. See the [README](https://github.com/wasix-org/wasixcc#wasix-v2-and-v1).
- `PURE=yes` passes the arguments through to clang, clang++ and wasm-ld unchanged.
