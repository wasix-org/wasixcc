use crate::{
    args::{LlvmLocation, Target, UserSettings},
    compiler::flags::{is_relocatable_flag, prepare_compiler_args, prepare_linker_args},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

mod flags;
mod response_file;

static WASM_OPT_ENABLED_FEATURES: &[&str] = &[
    "--enable-threads",
    "--enable-mutable-globals",
    "--enable-bulk-memory",
    "--enable-bulk-memory-opt",
    "--enable-exception-handling",
    "--enable-simd",
    "--enable-relaxed-simd",
    "--enable-extended-const",
];

// The wasm features the wasm32-wasixv2 driver enables by default (see the
// fork's WebAssembly::initFeatureMap and the EH default), so wasm-opt accepts
// everything clang emits for v2.
static WASM_OPT_ENABLED_FEATURES_V2: &[&str] = &[
    "--enable-threads",
    "--enable-mutable-globals",
    "--enable-bulk-memory",
    "--enable-bulk-memory-opt",
    "--enable-exception-handling",
    "--enable-simd",
    "--enable-relaxed-simd",
    "--enable-extended-const",
    "--enable-reference-types",
    "--enable-multivalue",
    "--enable-sign-ext",
    "--enable-nontrapping-float-to-int",
];

// What the v2 asyncify configuration compiles with: no wasm exceptions at all,
// after the user's flags so they cannot turn them back on.
const V2_ASYNCIFY_COMPILE_FLAGS: &[&str] = &[
    "-fno-exceptions",
    "-mno-exception-handling",
    // There is no dynamic linking, so -fPIC would only make the code larger and slower.
    "-fno-PIC",
];

// The v2 imports that unwind and rewind the stack in the asyncify
// configuration, all that the ABI allows to; asyncify instruments only the code
// that can reach them. `stack_restore` is not one: it never returns, and the
// host drops the stack that called it instead of unwinding it.
const V2_ASYNCIFY_IMPORTS: &str =
    "asyncify-imports@wasix_v2.clone,wasix_v2.clone3,wasix_v2.stack_save";

// Where the v2 sysroot keeps crt and libraries. The driver searches only this
// multiarch directory, not plain lib/.
const V2_SYSROOT_LIB_DIR: &str = "lib/wasm32-wasixv2";

// The compiler-rt builtins in the v2 sysroot. The fork's driver only looks for
// compiler-rt in clang's resource directory, which the LLVM release leaves
// empty, so wasixcc links this archive itself.
const V2_BUILTINS_LIB: &str = "libclang_rt.builtins.a";

// The first major version of LLVM with the v2 target.
pub(crate) const V2_MIN_LLVM_VERSION: u32 = 22;

// The module that v2 programs import the syscalls from. The sysroot decides it,
// so it has to be the one V2_ASYNCIFY_IMPORTS names.
const V2_IMPORT_MODULE: &str = "wasix_v2";

// The C++ runtime, with the names of the GNU one.
const CXX_RUNTIME_LIBS: &[&str] = &["c++", "c++abi", "unwind", "stdc++", "supc++"];

// The archives in a v2 sysroot that make up libc and the C++ runtime. Of these a
// process has one copy, the main program's.
const V2_RUNTIME_ARCHIVES: &[&str] = &["libc.a", "libc++.a", "libc++abi.a", "libunwind.a"];

// What these archives define although it is not theirs to share: every module has its
// own. A main program does not export these names.
const V2_MODULE_SYMBOLS: &[&str] = &[
    // libc has fallbacks for the forms of main, and for the hooks before and after it.
    "__main_argc_argv",
    "__main_void",
    "__wasm_main_argc",
    "__wasm_main_argv",
    "_init",
    "_fini",
    // A helper function of the compiler, of which libc++ has a copy.
    "__muloti4",
    // Internal functions of libunwind that are not hidden.
    "logAPIs",
    "logDWARF",
    "logUnwinding",
];

// The functions of libc that a side module should not define itself: it would use its own,
// but memory that one allocator hands out can reach the other's `free`.
const V2_ALLOCATOR_SYMBOLS: &[&str] = &[
    "malloc",
    "calloc",
    "realloc",
    "free",
    "aligned_alloc",
    "memalign",
    "posix_memalign",
];

// The mangled names of all forms of operator new, new[], delete and delete[].
const V2_OPERATOR_NEW_PREFIXES: &[&str] = &["_Znw", "_Zna", "_Zdl", "_Zda"];

// How the v2 linker generates code for LTO objects in the configurations with
// exception handling. The driver passes these for a link, except for the
// exception model, without which nothing is caught.
const V2_LTO_EXCEPTION_MODEL: &[&str] = &["-mllvm", "--exception-model=wasm"];
const V2_LTO_EH_FLAGS: &[&str] = &[
    "-mllvm",
    "-wasm-enable-eh",
    "-mllvm",
    "-wasm-enable-sjlj",
    "-mllvm",
    "-wasm-use-legacy-eh=false",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModuleKind {
    StaticMain,
    DynamicMain,
    SharedLibrary,
    ObjectFile,
}

impl ModuleKind {
    pub fn requires_pic(&self) -> bool {
        matches!(self, ModuleKind::DynamicMain | ModuleKind::SharedLibrary)
    }

    pub fn is_binary(&self) -> bool {
        matches!(
            self,
            ModuleKind::StaticMain | ModuleKind::DynamicMain | ModuleKind::SharedLibrary
        )
    }

    pub fn is_executable(&self) -> bool {
        matches!(self, ModuleKind::StaticMain | ModuleKind::DynamicMain)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WasmExceptionStyle {
    Off,
    Legacy,
    Exnref,
}

impl WasmExceptionStyle {
    pub fn is_enabled(&self) -> bool {
        !matches!(self, WasmExceptionStyle::Off)
    }

    pub fn is_legacy(&self) -> bool {
        matches!(self, WasmExceptionStyle::Legacy)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OptLevel {
    O0,
    O1,
    O2,
    O3,
    O4,
    Os,
    Oz,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DebugLevel {
    G0,
    G1,
    G2,
    G3,
}

/// Settings derived strictly from compiler flags.
#[derive(Debug)]
pub(crate) struct BuildSettings {
    opt_level: OptLevel,
    debug_level: DebugLevel,
    use_wasm_opt: bool,
    openmp: bool,
    relocatable: bool,
}

/// A single user-supplied token destined for the link stage. Flags (`-Wl`,
/// `-Xlinker`, forwarded `-L`/`-l`, ...) and file inputs (`.o`/`.a`/...) share
/// one ordered stream so their original left-to-right order survives: e.g.
/// `--whole-archive foo.a --no-whole-archive` must stay contiguous, otherwise
/// the bracket wraps nothing and `foo.a` is linked lazily outside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkToken {
    Flag(String),
    Input(PathBuf),
}

#[derive(Debug)]
pub(crate) struct PreparedArgs {
    compiler_args: Vec<String>,
    // User link-stage tokens in original order. wasixcc's own injected flags and
    // sysroot libs are added separately in `link_inputs`.
    link_args: Vec<LinkToken>,
    compiler_inputs: Vec<PathBuf>,
    output: Option<PathBuf>,
}

impl PreparedArgs {
    fn has_linker_inputs(&self) -> bool {
        self.link_args
            .iter()
            .any(|token| matches!(token, LinkToken::Input(_)))
    }

    fn is_relocatable_link(&self) -> bool {
        self.link_args
            .iter()
            .any(|token| matches!(token, LinkToken::Flag(flag) if is_relocatable_flag(flag)))
    }

    #[cfg(test)]
    fn linker_flags(&self) -> Vec<String> {
        self.link_args
            .iter()
            .filter_map(|token| match token {
                LinkToken::Flag(flag) => Some(flag.clone()),
                LinkToken::Input(_) => None,
            })
            .collect()
    }

    #[cfg(test)]
    fn linker_inputs(&self) -> Vec<PathBuf> {
        self.link_args
            .iter()
            .filter_map(|token| match token {
                LinkToken::Input(input) => Some(input.clone()),
                LinkToken::Flag(_) => None,
            })
            .collect()
    }

    // The ordered user link stream as `link_inputs` emits it to wasm-ld (flags
    // and inputs interleaved), for asserting relative order in tests.
    #[cfg(test)]
    fn link_stream(&self) -> Vec<String> {
        self.link_args
            .iter()
            .map(|token| match token {
                LinkToken::Flag(flag) => flag.clone(),
                LinkToken::Input(input) => input.to_string_lossy().into_owned(),
            })
            .collect()
    }
}

#[derive(Debug)]
pub(crate) struct State {
    user_settings: UserSettings,
    build_settings: BuildSettings,
    args: PreparedArgs,
    cxx: bool,
    temp_dir: PathBuf,
}

pub(crate) fn run(args: Vec<String>, mut user_settings: UserSettings, run_cxx: bool) -> Result<()> {
    let original_args = args.clone();

    let (args, build_settings) = prepare_compiler_args(args, &mut user_settings, run_cxx)?;

    tracing::debug!("User settings: {user_settings:?}");
    tracing::debug!("Build settings: {build_settings:?}");
    tracing::debug!("Compiler/linker args: {args:?}");

    // The v2 driver cannot link relocatably, see link_relocatable_v2.
    let relocatable = build_settings.relocatable && !user_settings.target.is_v2();

    if relocatable || (args.compiler_inputs.is_empty() && !args.has_linker_inputs()) {
        // If there are no inputs, just pass everything through to clang.
        // This lets us support invocations such as `wasixcc -dumpmachine`.
        //
        // A relocatable link (`-r`) goes the same way: it merges objects into
        // one object, so none of the module setup below applies, as there is
        // no crt, sysroot libs, entry point, or wasm-opt.
        let mut command = Command::new(user_settings.llvm_location.get_tool_path(if run_cxx {
            "clang++"
        } else {
            "clang"
        }));
        let user_set_linker = original_args.iter().any(|a| a.starts_with("-fuse-ld"));
        command.args(original_args);
        match user_settings.target {
            Target::Wasix => {
                command.args([OsStr::new("--target=wasm32-wasi")]);
            }
            Target::WasixV2 => {
                ensure_v2_llvm(&user_settings)?;
                command.args(v2_driver_args(&user_settings.sysroot_location()?));
            }
        }
        if !user_set_linker {
            let mut fuse_ld = OsString::from("-fuse-ld=");
            fuse_ld.push(user_settings.llvm_location.get_tool_path("wasm-ld"));
            command.arg(fuse_ld);
        }
        if relocatable {
            // clang's wasm driver doesn't infer -nostdlib from -r, so it still
            // adds crt1.o and the default libs and the merge fails on the
            // undefined `main` they bring in.
            command.arg("-nostdlib");
        }
        return run_command(command);
    }

    if user_settings.target.is_v2() {
        check_v2_supported(&user_settings, &build_settings)?;
        ensure_v2_llvm(&user_settings)?;
        // Merging objects needs nothing of the sysroot.
        let merges_objects = build_settings.relocatable && args.compiler_inputs.is_empty();
        if !merges_objects {
            check_v2_sysroot(&user_settings)?;
        }
        // A C++ link needs libc++. Check before compiling, so the error is
        // not a missing C++ header. Compile-only invocations (-c, -E) are
        // left to clang: they may not need the C++ library at all.
        if run_cxx && user_settings.module_kind().is_binary() && !build_settings.relocatable {
            ensure_v2_libcxx(&user_settings.ensure_sysroot_location()?)?;
        }
    }

    let temp_dir = tempfile::TempDir::new().context("Failed to create temporary directory")?;

    let mut state = State {
        user_settings,
        build_settings,
        args,
        cxx: run_cxx,
        temp_dir: temp_dir.path().to_owned(),
    };

    if !state.args.compiler_inputs.is_empty() {
        compile_inputs(&mut state)?;
    }

    if state.build_settings.relocatable && state.user_settings.module_kind().is_binary() {
        link_relocatable_v2(&state)?;
    } else if state.user_settings.module_kind().is_binary() {
        link_inputs(&state)?;

        // Run wasm-opt if:
        //  * Explicitly enabled in the user settings, or
        //  * It wasn't disabled in the compiler flags AND it wasn't explicitly disabled in the user settings
        if matches!(
            (
                state.build_settings.use_wasm_opt,
                state.user_settings.run_wasm_opt,
            ),
            (_, Some(true)) | (true, None)
        ) {
            run_wasm_opt(&state)?;
        }
    }

    if state.user_settings.module_kind().is_executable()
        && state.user_settings.generate_shell_script
    {
        generate_shell_script(&state)?;
    }

    tracing::info!("Done");
    Ok(())
}

pub(crate) fn link_only(args: Vec<String>, mut user_settings: UserSettings) -> Result<()> {
    let original_args = args.clone();

    let args = prepare_linker_args(args, &mut user_settings)?;

    if !user_settings.module_kind().is_binary() {
        bail!(
            "Only binaries can be linked, current module kind is: {:?}",
            user_settings.module_kind()
        );
    }

    tracing::debug!("User settings: {user_settings:?}");
    tracing::debug!("Linker args: {args:?}");

    if user_settings.target.is_v2() {
        ensure_v2_llvm(&user_settings)?;
    }

    if !args.has_linker_inputs() {
        // If there are no inputs, just pass everything through to wasm-ld.
        let mut command = Command::new(user_settings.llvm_location.get_tool_path("wasm-ld"));
        command.args(original_args);
        return run_command(command);
    }

    let build_settings = BuildSettings {
        opt_level: OptLevel::O0,
        debug_level: DebugLevel::G0,
        use_wasm_opt: user_settings.run_wasm_opt.unwrap_or(true),
        openmp: false,
        relocatable: user_settings.target.is_v2() && args.is_relocatable_link(),
    };

    if user_settings.target.is_v2() {
        check_v2_supported(&user_settings, &build_settings)?;
        if !build_settings.relocatable {
            check_v2_sysroot(&user_settings)?;
        }
    }

    let state = State {
        user_settings,
        build_settings,
        args,
        // TODO: is there a way to figure this out automatically?
        cxx: false,
        // Not used for linking
        temp_dir: PathBuf::from("."),
    };

    if state.build_settings.relocatable {
        return link_relocatable_v2(&state);
    }

    link_inputs(&state)?;

    if state.build_settings.use_wasm_opt {
        run_wasm_opt(&state)?;
    }

    tracing::info!("Done");
    Ok(())
}

fn output_path(state: &State) -> Result<PathBuf> {
    let output_path = if let Some(output) = &state.args.output {
        output.as_path()
    } else {
        match state.user_settings.module_kind() {
            ModuleKind::StaticMain | ModuleKind::DynamicMain | ModuleKind::SharedLibrary => {
                Path::new("a.out")
            }
            ModuleKind::ObjectFile => Path::new("a.o"),
        }
    };

    if state.user_settings.generate_shell_script {
        match output_path.extension() {
            Some(ext) if ext == OsStr::new("wasm") => Ok(output_path.to_owned()),
            _ => {
                let Some(file_name) = output_path.file_name() else {
                    bail!(
                        "Cannot deduce output file name from path: {}",
                        output_path.display()
                    )
                };
                let mut file_name = file_name.to_os_string();
                file_name.push(".wasm");
                Ok(output_path.with_file_name(file_name))
            }
        }
    } else {
        Ok(output_path.to_owned())
    }
}

fn shell_script_path(state: &State) -> Result<(PathBuf, OsString)> {
    assert!(
        state.user_settings.generate_shell_script,
        "Should only call this function when shell scripts are requested"
    );

    let output_path = output_path(state)?;
    assert!(
        matches!(output_path.extension(), Some(ext) if ext == OsStr::new("wasm")),
        "Output file name must have a .wasm extension"
    );

    let output_file_name = output_path
        .file_name()
        .expect("Output path should have a file name")
        .to_owned();

    let mut script_path = output_path;
    assert!(script_path.set_extension(""));
    Ok((script_path, output_file_name))
}

// Assemble the clang arguments shared by every per-input compile (everything
// after the tool name, minus the input and -o). Kept separate from spawning so
// it can be unit-tested.
fn build_compile_args(state: &State, sysroot_path: &Path) -> Vec<OsString> {
    if state.user_settings.target.is_v2() {
        return build_compile_args_v2(state, sysroot_path);
    }

    let mut command_args: Vec<&OsStr> = vec![
        OsStr::new("--sysroot"),
        sysroot_path.as_os_str(),
        OsStr::new("--target=wasm32-wasi"),
        OsStr::new("-c"),
        OsStr::new("-matomics"),
        OsStr::new("-mbulk-memory"),
        OsStr::new("-mmutable-globals"),
        OsStr::new("-pthread"),
        OsStr::new("-mthread-model"),
        OsStr::new("posix"),
        OsStr::new("-fno-trapping-math"),
        OsStr::new("-D_WASI_EMULATED_MMAN"),
        OsStr::new("-D_WASI_EMULATED_SIGNAL"),
        OsStr::new("-D_WASI_EMULATED_PROCESS_CLOCKS"),
    ];

    if state.user_settings.wasm_exceptions.is_enabled() {
        command_args.push(OsStr::new("-fwasm-exceptions"));

        command_args.push(OsStr::new("-mllvm"));
        command_args.push(OsStr::new("--wasm-enable-eh"));

        command_args.push(OsStr::new("-mllvm"));
        command_args.push(OsStr::new("--wasm-enable-sjlj"));

        if state.user_settings.wasm_exceptions.is_legacy() {
            command_args.push(OsStr::new("-mllvm"));
            command_args.push(OsStr::new("--wasm-use-legacy-eh=true"));
        } else {
            command_args.push(OsStr::new("-mllvm"));
            command_args.push(OsStr::new("--wasm-use-legacy-eh=false"));
        }
    } else {
        command_args.push(OsStr::new("-fno-exceptions"));
    }

    if state.user_settings.module_kind().requires_pic() || state.user_settings.pic {
        command_args.push(OsStr::new("-fPIC"));
        command_args.push(OsStr::new("-ftls-model=global-dynamic"));
        command_args.push(OsStr::new("-fvisibility=default"));
    } else {
        command_args.push(OsStr::new("-ftls-model=local-exec"));
    }

    match state.build_settings.debug_level {
        DebugLevel::G0 => (),
        DebugLevel::G1 => command_args.push(OsStr::new("-g1")),
        DebugLevel::G2 => command_args.push(OsStr::new("-g2")),
        DebugLevel::G3 => command_args.push(OsStr::new("-g3")),
    }

    for arg in &state.args.compiler_args {
        command_args.push(OsStr::new(arg.as_str()));
    }

    command_args.into_iter().map(OsString::from).collect()
}

// v2 compiles lean on the wasm32-wasixv2 driver defaults: threads, TLS model,
// wasm features and exnref EH with wasm SjLj all come from the target, so
// wasixcc only names the target and the sysroot. The asyncify configuration
// (WASM_EXCEPTIONS=no) turns wasm exception handling off, since asyncify
// cannot instrument it; setjmp is then a libc function.
fn build_compile_args_v2(state: &State, sysroot_path: &Path) -> Vec<OsString> {
    let mut command_args = v2_driver_args(sysroot_path);
    command_args.push(OsString::from("-c"));
    // Before the user's flags, as for v1, so that -fvisibility=hidden wins.
    if state.user_settings.pic && !state.user_settings.is_v2_asyncify() {
        command_args.extend(
            [
                "-fPIC",
                "-ftls-model=global-dynamic",
                "-fvisibility=default",
                // Modules have a virtual table each for one class. Clang tells final classes
                // by the address of theirs otherwise, so a dynamic_cast between modules fails.
                "-fno-assume-unique-vtables",
            ]
            .map(OsString::from),
        );
    }
    command_args.extend(state.args.compiler_args.iter().map(OsString::from));

    if !state.user_settings.wasm_exceptions.is_enabled() {
        for flag in V2_ASYNCIFY_COMPILE_FLAGS {
            command_args.push(OsString::from(flag));
        }
        return command_args;
    }

    // -fno-exceptions turns the driver's whole EH default off, wasm SjLj
    // included. setjmp is lowered by the compiler on v2 (its libc has no
    // callable setjmp), so any object calling it would then fail to link.
    // Keep SjLj and exnref on while C++ exceptions stay off.
    if v2_needs_sjlj_workaround(&state.args.compiler_args) {
        for flag in [
            "-mllvm",
            "-wasm-enable-sjlj",
            "-mllvm",
            "-wasm-use-legacy-eh=false",
        ] {
            command_args.push(OsString::from(flag));
        }
    }

    command_args
}

// Whether the compiler args turn off the v2 driver's EH default through
// -fno-exceptions alone. Explicit wasm EH choices (-mllvm EH options,
// disabling the features EH needs) are left to the user.
fn v2_needs_sjlj_workaround(compiler_args: &[String]) -> bool {
    let no_exceptions = compiler_args
        .iter()
        .rev()
        .find_map(|arg| match arg.as_str() {
            "-fno-exceptions" => Some(true),
            "-fexceptions" => Some(false),
            _ => None,
        })
        .unwrap_or(false);
    if !no_exceptions {
        return false;
    }

    let explicit_eh_choice = compiler_args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-mno-exception-handling"
                | "-mno-multivalue"
                | "-mno-reference-types"
                | "-fsjlj-exceptions"
                | "-fseh-exceptions"
                | "-fdwarf-exceptions"
        ) || {
            let option = arg.trim_start_matches('-');
            [
                "wasm-enable-eh",
                "wasm-enable-sjlj",
                "wasm-use-legacy-eh",
                "enable-emscripten-",
            ]
            .iter()
            .any(|prefix| option.starts_with(prefix))
        }
    });

    !explicit_eh_choice
}

// Driver arguments for every v2 clang invocation. The fork's LLVM release
// ships a default config (bin/wasm32-unknown-wasixv2.cfg) whose --sysroot
// points at the v1 exnref sysroot, so skip the config and always name the v2
// sysroot explicitly.
fn v2_driver_args(sysroot_path: &Path) -> Vec<OsString> {
    let mut sysroot_arg = OsString::from("--sysroot=");
    sysroot_arg.push(sysroot_path);
    vec![
        OsString::from(format!("--target={}", Target::WasixV2.triple())),
        OsString::from("--no-default-config"),
        sysroot_arg,
    ]
}

// Unlike v1, v2 has no system LLVM to fall back to, so say what to do instead of failing on
// a missing executable.
pub(crate) fn ensure_v2_llvm_exists(user_settings: &UserSettings) -> Result<()> {
    if user_settings.target.is_v2()
        && let LlvmLocation::DefaultPath(path) = &user_settings.llvm_location
        && !path.join("bin").exists()
    {
        bail!(
            "No LLVM toolchain for wasm32-wasixv2 found at {}. {}",
            path.display(),
            user_settings.target.install_hint()
        );
    }
    Ok(())
}

// v2 also needs the 22.x LLVM fork. An older clang takes the triple for plain WASI and
// compiles for something that is neither v1 nor v2.
pub(crate) fn ensure_v2_llvm(user_settings: &UserSettings) -> Result<()> {
    ensure_v2_llvm_exists(user_settings)?;
    let (LlvmLocation::DefaultPath(path) | LlvmLocation::UserProvided(path)) =
        &user_settings.llvm_location;
    if user_settings.target.is_v2()
        && let Some(version) = clang_major_version(path)
        && version < V2_MIN_LLVM_VERSION
    {
        bail!(
            "LLVM {version} at {} cannot build for wasm32-wasixv2, which needs version \
            {V2_MIN_LLVM_VERSION} or later of the wasix-org/llvm-project fork. {}",
            path.display(),
            user_settings.target.install_hint()
        );
    }
    Ok(())
}

// Clang's resource directory is named after its major version.
fn clang_major_version(llvm: &Path) -> Option<u32> {
    std::fs::read_dir(llvm.join("lib/clang"))
        .ok()?
        .filter_map(|entry| {
            let name = entry.ok()?.file_name();
            name.to_str()?.split('.').next()?.parse().ok()
        })
        .max()
}

// The first v2 sysroots are C only. Fail up front rather than on a missing C++ header or
// library.
fn ensure_v2_libcxx(sysroot_path: &Path) -> Result<()> {
    if !sysroot_path
        .join(V2_SYSROOT_LIB_DIR)
        .join("libc++.a")
        .exists()
    {
        bail!(
            "The wasm32-wasixv2 sysroot at {} has no libc++ ({V2_SYSROOT_LIB_DIR}/libc++.a), \
            which C++ programs need. Use a v2 sysroot that is built with the C++ runtimes.",
            sysroot_path.display()
        );
    }
    Ok(())
}

// Refuse a v2 sysroot of another ABI or build configuration. Programs would
// link with it, and then not load or not work.
fn check_v2_sysroot(user_settings: &UserSettings) -> Result<()> {
    const BUILD_INFO: &str = "share/wasixv2/build-info.json";

    let sysroot = user_settings.ensure_sysroot_location()?;
    let shown = sysroot.display();
    let rebuild = "Install or build a current one";
    let update = "Update wasixcc, or use a sysroot of the version it was made for";

    let info = match std::fs::read(sysroot.join(BUILD_INFO)) {
        Ok(info) => info,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            bail!(
                "{shown} is not a wasm32-wasixv2 sysroot: it has no {BUILD_INFO}. {}",
                user_settings.target.install_hint()
            )
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Could not read {BUILD_INFO} in {shown}"));
        }
    };
    let info: serde_json::Value = serde_json::from_slice(&info)
        .with_context(|| format!("Could not parse {BUILD_INFO} in {shown}"))?;

    match info["import_module"].as_str() {
        Some(V2_IMPORT_MODULE) => {}
        Some(module) => bail!(
            "The wasm32-wasixv2 sysroot at {shown} is for another version of the WASIX v2 ABI: \
            its syscalls are imports of `{module}`, not of `{V2_IMPORT_MODULE}`. {}.",
            // The name from before the ABI was stable; any other is a later one.
            if module == "wasixv2" { rebuild } else { update }
        ),
        None => bail!(
            "The wasm32-wasixv2 sysroot at {shown} is too old for this wasixcc: its {BUILD_INFO} \
            does not name the import module of the syscalls (`import_module`). {rebuild}."
        ),
    }

    let config = match info["config"].as_str() {
        Some(config @ ("eh" | "ehpic" | "asyncify")) => config,
        Some(config) => bail!(
            "The wasm32-wasixv2 sysroot at {shown} has the build configuration `{config}`, which \
            this wasixcc does not know. {update}."
        ),
        None => bail!(
            "The wasm32-wasixv2 sysroot at {shown} is incomplete: its {BUILD_INFO} does not name \
            its build configuration (`config`). {rebuild}."
        ),
    };
    // The two configurations with exception handling have the same headers, and
    // position-independent libraries also work in a static program.
    let eh = matches!(config, "eh" | "ehpic");
    let compiles_only = !user_settings.module_kind().is_binary();
    let (needed, fits) = match (user_settings.wasm_exceptions, user_settings.pic) {
        (WasmExceptionStyle::Off, _) => ("asyncify", config == "asyncify"),
        (_, true) => ("ehpic", config == "ehpic" || (compiles_only && eh)),
        (_, false) => ("eh", eh),
    };
    if !fits {
        bail!(
            "The wasm32-wasixv2 sysroot at {shown} has the build configuration `{config}`, but \
            WASM_EXCEPTIONS and PIC select `{needed}`. SYSROOT_PREFIX, unlike SYSROOT, finds the \
            sysroot of each configuration."
        );
    }
    Ok(())
}

// Fail before compiling if the result cannot work.
fn check_v2_supported(user_settings: &UserSettings, build_settings: &BuildSettings) -> Result<()> {
    if user_settings.is_v2_asyncify()
        && user_settings.module_kind().requires_pic()
        && !build_settings.relocatable
    {
        bail!(
            "WASM_EXCEPTIONS=no has no dynamic linking for wasm32-wasixv2: it cannot link a {}. \
            Leave WASM_EXCEPTIONS out, or link statically.",
            match user_settings.module_kind() {
                ModuleKind::SharedLibrary => "shared library",
                _ => "program that loads side modules (PIC=yes or MODULE_KIND=dynamic-main)",
            }
        );
    }
    Ok(())
}

fn compile_inputs(state: &mut State) -> Result<()> {
    let compiler_path = state
        .user_settings
        .llvm_location
        .get_tool_path(if state.cxx { "clang++" } else { "clang" });

    let sysroot_path = state.user_settings.ensure_sysroot_location()?;

    let command_args = build_compile_args(state, &sysroot_path);

    if state.user_settings.module_kind().is_binary() {
        // If we're linking later, we should compile each input separately

        let mut filename_counter = HashMap::new();

        for (index, input) in state.args.compiler_inputs.iter().enumerate() {
            let mut command = Command::new(&compiler_path);

            command.args(&command_args);

            command.arg(input);

            let output_path = {
                let input_name = input.file_name().unwrap_or_else(|| OsStr::new("output"));
                let counter = filename_counter.entry(input_name.to_owned()).or_insert(0);
                let mut output_name = input_name.to_owned();
                output_name.push(format!(".{}.o", counter));
                *counter += 1;
                state.temp_dir.join(output_name)
            };

            command.arg("-o").arg(&output_path);
            // Compiled objects follow the user link tokens, matching the prior
            // behaviour where they were appended after user inputs. For v2 they
            // precede all of them: wasm-ld leaves out an inline function or another
            // weak definition of an object if a shared library before it has one too,
            // and the module would then depend on that library's copy.
            let link_args = &mut state.args.link_args;
            let position = if state.user_settings.target.is_v2() {
                index
            } else {
                link_args.len()
            };
            link_args.insert(position, LinkToken::Input(output_path));

            run_command(command)?;
        }
    } else {
        // If we're not linking, just push all inputs to clang to get one output

        let mut command = Command::new(&compiler_path);

        command.args(&command_args);
        command.args(&state.args.compiler_inputs);
        if state.user_settings.module_kind().is_binary() {
            command.arg("--no-wasm-opt");
        }
        if let Some(output_path) = state.args.output.as_ref() {
            command.arg("-o").arg(output_path);
        }

        run_command(command)?;
    }

    Ok(())
}

fn link_inputs(state: &State) -> Result<()> {
    if state.user_settings.target.is_v2() {
        return link_inputs_v2(state);
    }

    let linker_path = state.user_settings.llvm_location.get_tool_path("wasm-ld");

    let sysroot_path = state.user_settings.ensure_sysroot_location()?;
    let sysroot_lib_path = sysroot_path.join("lib");
    let sysroot_lib_wasm32_path = sysroot_lib_path.join("wasm32-wasi");

    let args = build_link_args(state, &sysroot_lib_path, &sysroot_lib_wasm32_path)?;

    let mut command = Command::new(linker_path);
    command.args(args);

    run_command(command)
}

// v2 links through the clang driver, which knows the wasm32-wasixv2 link
// contract (crt1, shared imported memory, exports, stack size, EH options for
// LTO, but not all of them). wasixcc only adds the default libraries, see build_link_args_v2.
fn link_inputs_v2(state: &State) -> Result<()> {
    let driver_path = state.user_settings.llvm_location.get_tool_path("clang");
    let linker_path = state.user_settings.llvm_location.get_tool_path("wasm-ld");
    let sysroot_path = state.user_settings.ensure_sysroot_location()?;

    let kind = state.user_settings.module_kind();
    let export_args = if matches!(kind, ModuleKind::DynamicMain) {
        main_export_args_v2(state, &sysroot_path, &driver_path, &linker_path)?
    } else {
        MainExportArgs::default()
    };

    let output = output_path(state)?;
    let mut command = Command::new(&driver_path);
    command.args(build_link_args_v2(
        state,
        &sysroot_path,
        &linker_path,
        &export_args.args,
        &output,
    )?);
    run_command(command)?;

    if matches!(kind, ModuleKind::SharedLibrary) {
        warn_about_own_allocator_v2(&output);
    }
    Ok(())
}

// Linker arguments, and the file that they name.
#[derive(Default)]
struct MainExportArgs {
    args: Vec<OsString>,
    _file: Option<tempfile::NamedTempFile>,
}

// What a first link of a main program finds out.
struct ProbeLink {
    // The symbols with default visibility.
    exports: BTreeSet<String>,
    // What the linked side modules import, also if they define it themselves.
    imports: BTreeSet<String>,
    // The imports that neither they nor the program define.
    missing: BTreeSet<String>,
}

// The arguments that make a main program export what side modules use from it by name.
// This is an ABI. As on Linux it is what the libraries that the program is linked against
// use, or everything with default visibility for a -rdynamic. In addition, side modules
// get from it libc and the C++ runtime, and the type information that makes a C++ class one
// type in the program and in side modules.
//
// wasm-ld takes only single names, and would export hidden symbols for them too. So a first
// link finds out what there is with default visibility, and what linked side modules need from
// archives, which wasm-ld does not search for them.
fn main_export_args_v2(
    state: &State,
    sysroot_path: &Path,
    driver_path: &Path,
    linker_path: &Path,
) -> Result<MainExportArgs> {
    let temp_dir = tempfile::TempDir::new().context("Failed to create temporary directory")?;
    let output = temp_dir.path().join("main.wasm");
    // Links with everything exported, and with `undefined` so that archives are searched for
    // it.
    let link_once = |undefined: &BTreeSet<String>| -> Result<ProbeLink> {
        let mut args: Vec<OsString> = Vec::new();
        for flag in [
            "--export-dynamic",
            // The real link reports what is missing, if anything uses it.
            "--unresolved-symbols=ignore-all",
            // Names the files, unlike --trace also shared libraries.
            "--verbose",
            "--strip-all",
            "--lto-O0",
        ] {
            args.extend(["-Xlinker".into(), flag.into()]);
        }
        for name in undefined {
            args.extend(["-Xlinker".into(), format!("--undefined={name}").into()]);
        }
        let mut command = Command::new(driver_path);
        command.args(build_link_args_v2(
            state,
            sysroot_path,
            linker_path,
            &args,
            &output,
        )?);
        tracing::info!("Executing build command: {command:?}");
        let result = command
            .output()
            .with_context(|| format!("Failed to run {}", driver_path.display()))?;
        let log = String::from_utf8_lossy(&result.stderr);
        if !result.status.success() {
            for line in log.lines().filter(|line| {
                let message = line.strip_prefix("wasm-ld: ");
                message.is_none_or(|m| m.starts_with("error:") || m.starts_with("warning:"))
            }) {
                eprintln!("{line}");
            }
            bail!("Linking failed with {}", result.status);
        }

        let module = std::fs::read(&output)
            .with_context(|| format!("Could not read {}", output.display()))?;
        let exports = module_exports(&module).context("The linker wrote a malformed module")?;
        let side_modules: Vec<Vec<u8>> = log
            .lines()
            .filter_map(|line| line.split_once(": Loading: "))
            .filter_map(|(_, input)| std::fs::read(input).ok())
            .filter(|input| is_side_module(input))
            .collect();
        let mut imports = BTreeSet::new();
        let mut provided = BTreeSet::new();
        for module in &side_modules {
            let malformed = "A linked side module is malformed";
            imports.extend(module_symbol_imports(module).context(malformed)?);
            provided.extend(module_exports(module).context(malformed)?);
        }
        let owned = |names: &BTreeSet<&str>| names.iter().map(|name| name.to_string()).collect();
        Ok(ProbeLink {
            exports: owned(&exports),
            missing: owned(&(&(&imports - &provided) - &exports)),
            imports: owned(&imports),
        })
    };

    let ProbeLink {
        mut exports,
        imports,
        missing,
    } = link_once(&BTreeSet::new())?;
    if !missing.is_empty() {
        exports = link_once(&missing)?.exports;
    }

    let everything = exports_everything(&state.args.link_args);
    let runtime = v2_runtime_symbols(sysroot_path)?;
    let mut file = tempfile::NamedTempFile::new().context("Failed to create temporary file")?;
    let mut list = String::new();
    if everything {
        list.push_str("--export-dynamic\n");
    }
    for name in &exports {
        if missing.contains(name) {
            list.push_str(&format!("--undefined={name}\n"));
        }
        // Also what a side module defines itself: it can be C++ data that has to be one
        // object, such as a `static` variable of an inline function. The host decides.
        if !everything
            && (runtime.contains(name)
                || imports.contains(name)
                || name.starts_with("_ZTI")
                || name.starts_with("_ZTS"))
        {
            list.push_str(&format!("--export-if-defined={name}\n"));
        }
    }
    file.write_all(list.as_bytes())
        .context("Failed to write temporary file")?;
    // The driver would read the file itself without the -Wl.
    let mut arg = OsString::from("-Wl,@");
    arg.push(file.path());
    Ok(MainExportArgs {
        args: vec![arg],
        _file: Some(file),
    })
}

fn exports_everything(link_args: &[LinkToken]) -> bool {
    link_args.iter().any(|token| {
        matches!(token, LinkToken::Flag(flag) if matches!(
            flag.as_str(),
            "-rdynamic" | "-E" | "-export-dynamic" | "--export-dynamic" | "-export-all" | "--export-all"
        ))
    })
}

// Warn about a side module with an allocator of its own. It works as long as each piece of
// memory stays with one allocator.
fn warn_about_own_allocator_v2(output: &Path) {
    // The output can be a pipe or a device, which cannot be read back.
    if !output.is_file() {
        return;
    }
    let Ok(module) = std::fs::read(output) else {
        return;
    };
    let exports = module_exports(&module).unwrap_or_default();
    let own = exports
        .iter()
        .filter(|name| V2_ALLOCATOR_SYMBOLS.contains(name))
        .copied()
        .collect::<Vec<_>>();
    if !own.is_empty() {
        eprintln!(
            "warning: the side module {} defines {} itself. The program crashes if memory from \
            it is freed by libc or another module, or the other way round",
            output.display(),
            own.join(", ")
        );
    }
    if exports.iter().any(|name| {
        V2_OPERATOR_NEW_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
    }) {
        eprintln!(
            "warning: the side module {} defines operator new or delete itself. The program \
            crashes if they do not use malloc and free, and memory from them is freed by the C++ \
            library or another module, or the other way round",
            output.display()
        );
    }
}

// Reads the parts of a WebAssembly module that wasixcc needs.
struct WasmReader<'a>(&'a [u8]);

impl<'a> WasmReader<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (byte, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(*byte)
    }

    fn number(&mut self) -> Option<u64> {
        let (mut value, mut shift) = (0, 0);
        loop {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            if shift > 63 {
                return None;
            }
        }
    }

    // Bytes that follow their length.
    fn block(&mut self) -> Option<&'a [u8]> {
        let size = self.number()?.try_into().ok()?;
        let (block, rest) = self.0.split_at_checked(size)?;
        self.0 = rest;
        Some(block)
    }

    fn name(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.block()?).ok()
    }

    fn limits(&mut self) -> Option<()> {
        let flags = self.byte()?;
        self.number()?;
        if flags & 1 != 0 {
            self.number()?;
        }
        Some(())
    }
}

// The contents of a module's first section of a kind, empty if it has none.
fn module_section(module: &[u8], kind: u8) -> Option<WasmReader<'_>> {
    let mut sections = WasmReader(module.strip_prefix(b"\0asm\x01\0\0\0")?);
    while !sections.0.is_empty() {
        let id = sections.byte()?;
        let section = sections.block()?;
        if id == kind {
            return Some(WasmReader(section));
        }
    }
    Some(WasmReader(&[0]))
}

// Side modules begin with a custom section of this name.
fn is_side_module(module: &[u8]) -> bool {
    module.starts_with(b"\0asm\x01\0\0\0\0")
        && module_section(module, 0).and_then(|mut section| section.name()) == Some("dylink.0")
}

// The names that a WebAssembly module exports, or None if it is malformed.
fn module_exports(module: &[u8]) -> Option<BTreeSet<&str>> {
    let mut section = module_section(module, 7)?;
    (0..section.number()?)
        .map(|_| {
            let name = section.name()?;
            let _kind = section.byte()?;
            let _index = section.number()?;
            Some(name)
        })
        .collect()
}

// The symbols that a side module takes from other modules or itself, or None if it is
// malformed.
fn module_symbol_imports(module: &[u8]) -> Option<BTreeSet<&str>> {
    let mut section = module_section(module, 2)?;
    let mut symbols = BTreeSet::new();
    for _ in 0..section.number()? {
        let (namespace, name) = (section.name()?, section.name()?);
        let kind = section.byte()?;
        match kind {
            // A function.
            0 => {
                section.number()?;
            }
            // A table, with the type of its elements.
            1 => {
                section.byte()?;
                section.limits()?;
            }
            // A memory.
            2 => section.limits()?,
            // A global, with its type and whether it is mutable.
            3 => {
                section.byte()?;
                section.byte()?;
            }
            // An exception tag.
            4 => {
                section.byte()?;
                section.number()?;
            }
            _ => return None,
        }
        if matches!((namespace, kind), ("env", 0) | ("GOT.func" | "GOT.mem", 3)) {
            symbols.insert(name);
        }
    }
    Some(symbols)
}

// The names that libc and the C++ runtime define. Reading them from the sysroot's archives
// keeps them and the sysroot in step. Hidden ones are among them.
fn v2_runtime_symbols(sysroot_path: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for name in V2_RUNTIME_ARCHIVES {
        let path = sysroot_path.join(V2_SYSROOT_LIB_DIR).join(name);
        let archive = match std::fs::read(&path) {
            Ok(archive) => archive,
            // A sysroot can come without the C++ runtime; a link that needs it fails later.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("Could not read {}", path.display()));
            }
        };
        let symbols = archive_symbols(&archive)
            .with_context(|| format!("{} has no symbol index", path.display()))?;
        names.extend(
            symbols
                .filter(|symbol| !V2_MODULE_SYMBOLS.contains(symbol))
                .map(str::to_owned),
        );
    }
    Ok(names)
}

// The symbols that an archive defines, from its index: the first member, called `/`,
// with a big-endian count, as many offsets and the names, each with a NUL at its end.
fn archive_symbols(archive: &[u8]) -> Option<impl Iterator<Item = &str>> {
    const HEADER_SIZE: usize = 60;

    let member = archive.strip_prefix(b"!<arch>\n")?;
    let (header, contents) = member.split_at_checked(HEADER_SIZE)?;
    if !header.starts_with(b"/ ") {
        return None;
    }
    let size = std::str::from_utf8(&header[48..58]).ok()?.trim_end();
    let index = contents.get(..size.parse().ok()?)?;
    let (count, index) = index.split_first_chunk()?;
    let count = u32::from_be_bytes(*count) as usize;
    let names = std::str::from_utf8(index.get(count.checked_mul(4)?..)?).ok()?;
    Some(names.split_terminator('\0').take(count))
}

// A relocatable link (`-r`) merges objects into one object, without crt, libraries
// or wasm-opt. The driver passes --shared-memory for every v2 link, which wasm-ld
// refuses together with -r, so this runs wasm-ld itself.
fn link_relocatable_v2(state: &State) -> Result<()> {
    let mut command = Command::new(state.user_settings.llvm_location.get_tool_path("wasm-ld"));
    command.args(build_relocatable_link_args_v2(state)?);
    run_command(command)
}

fn build_relocatable_link_args_v2(state: &State) -> Result<Vec<OsString>> {
    let mut args = ["-m", "wasm32", "-r"].map(OsString::from).to_vec();
    if state.user_settings.wasm_exceptions.is_enabled() {
        args.extend(
            [V2_LTO_EH_FLAGS, V2_LTO_EXCEPTION_MODEL]
                .concat()
                .into_iter()
                .map(OsString::from),
        );
    }
    for token in &state.args.link_args {
        match token {
            LinkToken::Flag(flag)
                if is_relocatable_flag(flag)
                    || flag == "-nodefaultlibs"
                    || flag == "-nostartfiles"
                    || flag == "-rdynamic" => {}
            LinkToken::Flag(flag) => args.push(OsString::from(flag)),
            LinkToken::Input(input) => args.push(input.clone().into_os_string()),
        }
    }
    args.push(OsString::from("-o"));
    args.push(output_path(state)?.into_os_string());
    Ok(args)
}

// The library that a link token names, and how many tokens name it: -l<name>,
// --library=<name> or either option with the name in the next token, which can also be
// the archive's file name (-l:lib<name>.a).
fn named_library<'a>(token: &'a LinkToken, rest: &'a [LinkToken]) -> Option<(&'a str, usize)> {
    let LinkToken::Flag(flag) = token else {
        return None;
    };
    let (name, length) = if matches!(flag.as_str(), "-l" | "--library") {
        let name = match rest.first()? {
            LinkToken::Flag(name) => name.as_str(),
            LinkToken::Input(name) => name.to_str()?,
        };
        (name, 2)
    } else {
        let name = flag
            .strip_prefix("--library=")
            .or_else(|| flag.strip_prefix("-l"))?;
        (name, 1)
    };
    let name = match name.strip_prefix(':') {
        Some(file) => archive_library(file)?,
        None => name,
    };
    Some((name, length))
}

fn archive_library(file_name: &str) -> Option<&str> {
    file_name.strip_prefix("lib")?.strip_suffix(".a")
}

// Assemble the clang driver arguments for a v2 link (everything after the tool
// name). Kept separate from spawning so it can be unit-tested; it only touches
// the filesystem to check the sysroot has the libraries it links. `export_args` are
// those of main_export_args_v2 for a main program that is PIC.
fn build_link_args_v2(
    state: &State,
    sysroot_path: &Path,
    linker_path: &Path,
    export_args: &[OsString],
    output: &Path,
) -> Result<Vec<OsString>> {
    let link_args = &state.args.link_args;
    let no_default_libs = link_args
        .iter()
        .any(|token| matches!(token, LinkToken::Flag(flag) if flag == "-nodefaultlibs"));

    let mut args = v2_driver_args(sysroot_path);

    let mut fuse_ld = OsString::from("-fuse-ld=");
    fuse_ld.push(linker_path);
    args.push(fuse_ld);

    // LTO generates code in the linker, for which the driver takes the options
    // from its own exception handling flags.
    if state.user_settings.wasm_exceptions.is_enabled() {
        for flag in V2_LTO_EXCEPTION_MODEL {
            args.extend([OsString::from("-Xlinker"), OsString::from(flag)]);
        }
    } else {
        args.extend(V2_ASYNCIFY_COMPILE_FLAGS.iter().map(OsString::from));
    }

    // The driver would link compiler-rt from clang's resource directory,
    // where the LLVM release has none. Take over the default libraries
    // (-lpthread -lc and the builtins, plus the C++ runtime for C++) and link
    // the builtins from the sysroot instead. crt1 still comes from the driver.
    args.push(OsString::from("-nodefaultlibs"));

    let kind = state.user_settings.module_kind();
    if kind.requires_pic() {
        let mut flags = vec![
            "--experimental-pic",
            "--export=__wasm_init_tls",
            "--export=__tls_base",
            "--export=__tls_size",
            "--export=__tls_align",
            "--export-if-defined=__wasm_apply_data_relocs",
            "--export-if-defined=__wasm_apply_tls_relocs",
        ];
        if matches!(kind, ModuleKind::DynamicMain) {
            // The linker's own symbols are private, so they are listed.
            flags.extend([
                "-pie",
                "--export-memory",
                "--export-if-defined=__indirect_function_table",
                "--export-if-defined=__c_longjmp",
                "--export-if-defined=__cpp_exception",
            ]);
        } else {
            args.push(OsString::from("-nostartfiles"));
            flags.extend([
                "-shared",
                "--no-entry",
                "--unresolved-symbols=import-dynamic",
            ]);
            // The host decides which definition a side module uses if other modules have
            // one too: mostly its own, but C++ needs some data to be the same everywhere.
            // -Bsymbolic, the default for v1, would bind that too.
            if state.user_settings.link_symbolic == Some(true) {
                flags.push("-Bsymbolic");
            }
        }
        for flag in flags {
            args.extend([OsString::from("-Xlinker"), OsString::from(flag)]);
        }
    }

    // An 8 MiB stack, as for v1 and the Linux main thread, instead of the
    // driver's 1 MiB. It follows the driver's default and precedes the user's
    // link tokens, so a user `-z stack-size=` still wins.
    // Function table indices 1 and 2 must stay empty: they are SIG_IGN and
    // SIG_HOLD, and the wasix_v2 ABI (signal-callback-register) passes signal
    // handlers as table indices. wasm-ld's default table base of 1 would put
    // the first address-taken function at SIG_IGN. Index 0 stays null, as
    // always. PIC modules receive their table base from the host loader.
    for flag in ["-z", "stack-size=8388608", "--table-base=3"]
        .into_iter()
        .filter(|flag| {
            !matches!(kind, ModuleKind::SharedLibrary)
                && (!kind.requires_pic() || *flag != "--table-base=3")
        })
    {
        args.push(OsString::from("-Xlinker"));
        args.push(OsString::from(flag));
    }

    // Libraries to leave out, although the user names them. A side module takes libc
    // and the C++ runtime from the main program; a second copy of their state in the
    // module crashes. A dynamic main program gets them whole below, and all of their
    // symbols would be duplicates. (libm, libpthread and others are empty in the
    // sysroot, and a project may have its own library of such a name.)
    // libomp needs the C++ runtime.
    let links_cxx =
        state.cxx || state.user_settings.include_cpp_symbols || state.build_settings.openmp;
    let provided = |library: &str| {
        let libc = library == "c";
        let cxx = CXX_RUNTIME_LIBS.contains(&library);
        match kind {
            ModuleKind::SharedLibrary => libc || cxx,
            ModuleKind::DynamicMain => !no_default_libs && (libc || (cxx && links_cxx)),
            _ => false,
        }
    };
    // The same, given by its path.
    let sysroot_lib_dir = sysroot_path.join(V2_SYSROOT_LIB_DIR);
    let provided_file = |path: &Path| {
        path.file_name()
            .and_then(OsStr::to_str)
            .and_then(archive_library)
            .is_some_and(provided)
            && path
                .parent()
                .and_then(|dir| dir.canonicalize().ok())
                .is_some_and(|dir| sysroot_lib_dir.canonicalize().is_ok_and(|lib| lib == dir))
    };

    // The user's link tokens, in order. They go to wasm-ld verbatim through
    // -Xlinker, which (unlike -Wl,) never splits a flag at commas. So do inputs: one
    // can be the value of a flag before it that wasixcc does not know (-soname x.so).
    let mut rest = link_args.as_slice();
    while let Some((token, following)) = rest.split_first() {
        rest = following;
        if let Some((library, length)) = named_library(token, following) {
            // See build_link_args: the GNU C++ runtime maps to libc++.
            let gnu_cxx = matches!(library, "stdc++" | "supc++");
            if gnu_cxx && !provided(library) {
                args.push(OsString::from("-lc++"));
                args.push(OsString::from("-lc++abi"));
            }
            if gnu_cxx || provided(library) {
                rest = &following[length - 1..];
                continue;
            }
        }
        match token {
            LinkToken::Flag(flag) if flag == "-nodefaultlibs" => {}
            LinkToken::Flag(flag) if flag == "-nostartfiles" => {
                args.push(OsString::from("-nostartfiles"))
            }
            // See main_export_args_v2. It means nothing for other modules.
            LinkToken::Flag(flag) if flag == "-rdynamic" => {}
            // The driver puts these before the sysroot's directory, so that a project's
            // own library comes before one of the same name in the sysroot.
            LinkToken::Flag(flag) if flag == "-L" => {
                args.push(OsString::from(flag));
                if let Some((LinkToken::Flag(dir), following)) = rest.split_first() {
                    args.push(OsString::from(dir));
                    rest = following;
                }
            }
            LinkToken::Flag(flag) if flag.starts_with("-L") => args.push(OsString::from(flag)),
            // Common in distributions' default flags. wasm-ld does not know them, and the
            // host binds functions like that.
            LinkToken::Flag(flag)
                if matches!(
                    flag.as_str(),
                    "-Bsymbolic-functions" | "-Bsymbolic-non-weak-functions"
                ) => {}
            LinkToken::Flag(flag)
                if state.user_settings.is_v2_asyncify()
                    && matches!(flag.as_str(), "-pie" | "--pie") => {}
            LinkToken::Flag(flag) => {
                args.push(OsString::from("-Xlinker"));
                args.push(OsString::from(flag));
            }
            LinkToken::Input(input) if provided_file(input) => {}
            LinkToken::Input(input) => {
                args.push(OsString::from("-Xlinker"));
                args.push(input.clone().into_os_string());
            }
        }
    }

    // As for v1, libomp is not part of the sysroot: the user passes its path with -L.
    if state.build_settings.openmp {
        args.push(OsString::from("-lomp"));
    }

    if !no_default_libs && !matches!(kind, ModuleKind::SharedLibrary) {
        // The same order the driver uses: C++ runtime, -lpthread -lc, builtins.
        if links_cxx {
            ensure_v2_libcxx(sysroot_path)?;
            // Side modules resolve the C++ runtime against the dynamic main,
            // so it needs all of it, as for v1.
            let whole = matches!(kind, ModuleKind::DynamicMain);
            if whole {
                args.extend(["-Xlinker", "--whole-archive"].map(OsString::from));
            }
            args.push(OsString::from("-lc++"));
            args.push(OsString::from("-lc++abi"));
            if whole {
                args.extend(["-Xlinker", "--no-whole-archive"].map(OsString::from));
            }
        }

        args.push(OsString::from("-lpthread"));
        if matches!(kind, ModuleKind::DynamicMain) {
            args.extend(["-Xlinker", "--whole-archive"].map(OsString::from));
        }
        args.push(OsString::from("-lc"));
        if matches!(kind, ModuleKind::DynamicMain) {
            args.extend(["-Xlinker", "--no-whole-archive"].map(OsString::from));
        }
    }

    // The compiler's helper functions (for long double, __int128, ...) are not
    // part of what a main program exports, so side modules link them as well.
    if !no_default_libs {
        let builtins = sysroot_path.join(V2_SYSROOT_LIB_DIR).join(V2_BUILTINS_LIB);
        if !builtins.exists() {
            bail!(
                "The wasm32-wasixv2 sysroot at {} has no compiler-rt builtins \
                ({V2_SYSROOT_LIB_DIR}/{V2_BUILTINS_LIB})",
                sysroot_path.display()
            );
        }
        args.push(builtins.into_os_string());
    }

    args.extend(export_args.iter().cloned());
    args.push(OsString::from("-o"));
    args.push(output.as_os_str().to_owned());

    Ok(args)
}

// Assemble the full wasm-ld argument vector (everything after the tool name).
// Kept separate from spawning so the ordering can be unit-tested.
fn build_link_args(
    state: &State,
    sysroot_lib_path: &Path,
    sysroot_lib_wasm32_path: &Path,
) -> Result<Vec<OsString>> {
    let module_kind = state.user_settings.module_kind();
    let no_default_libs = state
        .args
        .link_args
        .iter()
        .any(|token| matches!(token, LinkToken::Flag(flag) if flag == "-nodefaultlibs"));
    let no_start_files = state
        .args
        .link_args
        .iter()
        .any(|token| matches!(token, LinkToken::Flag(flag) if flag == "-nostartfiles"));
    let mut args: Vec<OsString> = Vec::new();

    let mut push = |arg: &str| args.push(OsString::from(arg));

    push("--extra-features=atomics");
    push("--extra-features=bulk-memory");
    push("--extra-features=mutable-globals");
    push("--shared-memory");
    push("--max-memory=4294967296"); // TODO: make configurable
    push("--import-memory");
    push("--export-dynamic");
    push("--export=__wasm_call_ctors");
    // Do not demangle the function names (happens by default)
    push("--no-demangle");

    if state.user_settings.wasm_exceptions.is_enabled() {
        push("-mllvm");
        push("--wasm-enable-eh");
        push("-mllvm");
        push("--wasm-enable-sjlj");

        if state.user_settings.wasm_exceptions.is_legacy() {
            push("-mllvm");
            push("--wasm-use-legacy-eh=true");
        } else {
            push("-mllvm");
            push("--wasm-use-legacy-eh=false");
        }

        // Use native wasm exceptions
        push("-mllvm");
        push("--exception-model=wasm");
    }

    push("--export=__wasm_init_tls");
    push("--export=__wasm_signal");
    push("--export=__tls_size");
    push("--export=__tls_align");
    push("--export=__tls_base");
    push("--export-if-defined=__indirect_function_table"); // needed for reflection and call_dynamic

    if module_kind.is_executable() {
        push("--export-if-defined=__stack_pointer");
        push("--export-if-defined=__heap_base");
        push("--export-if-defined=__data_end");
    }

    if matches!(module_kind, ModuleKind::DynamicMain) {
        push("--whole-archive");
        push("--export-all");
    }

    // Make sysroots libs available to all modules so they can optionally
    // link against them if needed, even when we don't.
    let mut lib_arg = OsString::new();
    lib_arg.push("-L");
    lib_arg.push(sysroot_lib_path);
    args.push(lib_arg);

    let mut lib_arg = OsString::new();
    lib_arg.push("-L");
    lib_arg.push(sysroot_lib_wasm32_path);
    args.push(lib_arg);

    let mut push = |arg: &str| args.push(OsString::from(arg));

    if module_kind.is_executable() && !no_default_libs {
        push("-lwasi-emulated-getpid");
        push("-lwasi-emulated-mman");
        push("-lwasi-emulated-process-clocks");
        push("-lc");
        push("-lresolv");
        push("-lrt");
        push("-lm");
        push("-lpthread");
        push("-lutil");
    }

    if matches!(module_kind, ModuleKind::DynamicMain) {
        push("--no-whole-archive");
    }

    // -fopenmp is a compiler-driver flag and cannot be forwarded to wasm-ld.
    // The caller supplies libomp's search path just like any other -L path.
    if state.build_settings.openmp {
        push("-lomp");
    }

    // The WASIX libomp archive references the C++ runtime. Shared modules do
    // not otherwise receive it, and executables should receive only one copy.
    if state.build_settings.openmp
        || (module_kind.is_executable() && (state.cxx || state.user_settings.include_cpp_symbols))
    {
        // Side modules resolve the C++ runtime against the dynamic main, so it
        // needs the whole archive rather than the subset its own objects
        // reference; a lazy link leaves the rest unresolvable at dlopen.
        let whole_archive_cxx_runtime = matches!(module_kind, ModuleKind::DynamicMain)
            && (state.cxx || state.user_settings.include_cpp_symbols);
        if whole_archive_cxx_runtime {
            push("--whole-archive");
        }
        push("-lc++");
        push("-lc++abi");
        if state.user_settings.wasm_exceptions.is_enabled() {
            push("-lunwind");
        }
        if whole_archive_cxx_runtime {
            push("--no-whole-archive");
        }
    }

    // Link as much as needed out of libclang_rt.builtins regardless of module kind.
    push("-lclang_rt.builtins-wasm32");

    if module_kind.requires_pic() {
        push("--experimental-pic");
        push("--export-if-defined=__wasm_apply_data_relocs");
        push("--export-if-defined=__wasm_apply_tls_relocs");
    }

    match module_kind {
        ModuleKind::StaticMain => {
            // TODO: make configurable
            push("-z");
            push("stack-size=8388608");
        }

        ModuleKind::DynamicMain => {
            push("-pie");
            push("-lcommon-tag-stubs");
        }

        ModuleKind::SharedLibrary => {
            push("-shared");
            push("--no-entry");
            push("--unresolved-symbols=import-dynamic");
            if state.user_settings.link_symbolic.unwrap_or(true) {
                push("-Bsymbolic");
            }
        }

        ModuleKind::ObjectFile => panic!("Internal error: object files can't be linked"),
    }

    // User link tokens as one ordered stream, so --whole-archive/--no-whole-archive
    // pairs keep their archive bracketed. Placed after the DynamicMain whole-archive
    // block: a trailing user -l for a lib that block already force-included would
    // otherwise re-pull it and produce a duplicate-symbol error. Lazy resolution
    // still binds user objects to the sysroot -lc above.
    for token in &state.args.link_args {
        match token {
            LinkToken::Flag(flag) if flag == "-nodefaultlibs" => {}
            LinkToken::Flag(flag) if flag == "-nostartfiles" => {}
            // -lstdc++/-lsupc++ are the GNU C++ runtime. We only have Clang's
            // libc++. Auto-replace references to the GNU one and pull in
            // Clang's instead, so consumers that hardcode GNU work automatically.
            LinkToken::Flag(flag) if flag == "-lstdc++" || flag == "-lsupc++" => {
                args.push(OsString::from("-lc++"));
                args.push(OsString::from("-lc++abi"));
            }
            LinkToken::Flag(flag) => args.push(OsString::from(flag)),
            LinkToken::Input(input) => args.push(input.clone().into_os_string()),
        }
    }

    if !no_start_files {
        if module_kind.is_executable() {
            args.push(sysroot_lib_wasm32_path.join("crt1.o").into_os_string());
        } else {
            args.push(sysroot_lib_wasm32_path.join("scrt1.o").into_os_string());
        }
    }

    args.push(OsString::from("-o"));
    args.push(output_path(state)?.into_os_string());

    Ok(args)
}

// Build the wasm-opt command, up to (excluding) the input file. None if there
// is nothing for wasm-opt to do.
fn build_wasm_opt_command(state: &State) -> Option<Command> {
    let mut command = Command::new(
        state
            .user_settings
            .binaryen_location
            .get_tool_path("wasm-opt"),
    );

    if !state.user_settings.wasm_opt_suppress_default {
        // v2 modules use exnref EH, which needs no conversion, or are built for
        // the asyncify configuration, which only the imports that unwind make
        // asyncify instrument.
        if state.user_settings.target.is_v2() {
            if !state.user_settings.wasm_exceptions.is_enabled() {
                command.arg("--asyncify");
                command.arg(format!("--pass-arg={V2_ASYNCIFY_IMPORTS}"));
            }
        } else {
            match state.user_settings.wasm_exceptions {
                WasmExceptionStyle::Exnref => {
                    // No conversion to exnref needed
                }
                WasmExceptionStyle::Legacy => {
                    // Convert old eh to new exnref
                    command.arg("--emit-exnref");
                }
                WasmExceptionStyle::Off => {
                    command.arg("--asyncify");
                }
            }
        }

        if !state
            .user_settings
            .wasm_opt_flags
            .iter()
            .any(|o| o.starts_with("-O"))
        {
            match state.build_settings.opt_level {
                // -O0 does nothing, no need to specify it
                OptLevel::O0 => (),
                OptLevel::O1 => {
                    command.arg("-O1");
                }
                OptLevel::O2 => {
                    command.arg("-O2");
                }
                OptLevel::O3 => {
                    command.arg("-O3");
                }
                OptLevel::O4 => {
                    command.arg("-O4");
                }
                OptLevel::Os => {
                    command.arg("-Os");
                }
                OptLevel::Oz => {
                    command.arg("-Oz");
                }
            }
        }
    }

    command.args(&state.user_settings.wasm_opt_flags);

    // Nothing to do without any passes.
    command.get_args().next()?;

    match state.build_settings.debug_level {
        DebugLevel::G0 => (),
        DebugLevel::G1 | DebugLevel::G2 | DebugLevel::G3 => {
            command.arg("-g");
        }
    }

    command.arg("--no-validation");

    command.args(match state.user_settings.target {
        Target::Wasix => WASM_OPT_ENABLED_FEATURES,
        Target::WasixV2 => WASM_OPT_ENABLED_FEATURES_V2,
    });

    Some(command)
}

fn run_wasm_opt(state: &State) -> Result<()> {
    let Some(mut command) = build_wasm_opt_command(state) else {
        tracing::info!("Skipping wasm-opt as no passes were specified or needed");
        return Ok(());
    };

    let output_path = output_path(state)?;

    command.arg("-o");
    command.arg(&output_path);

    if state.user_settings.wasm_opt_preserve_unoptimized {
        let tempdir = tempfile::TempDir::new()
            .context("Failed to create temporary directory for wasm-opt")?;
        let unoptimized_path = tempdir.path().join("unoptimized.wasm");
        std::fs::copy(output_path, &unoptimized_path)
            .context("Failed to create copy of unoptimized artifact before running wasm-opt")?;
        command.arg(&unoptimized_path);
        match run_command(command) {
            Ok(()) => Ok(()),
            Err(e) => {
                let kept_path = tempdir.keep();
                eprintln!(
                    "failed to run wasm-opt, preserving unoptimized artifact at {}",
                    kept_path.display()
                );
                Err(e)
            }
        }
    } else {
        command.arg(&output_path);
        run_command(command)
    }
}

fn generate_shell_script(state: &State) -> Result<()> {
    fn write_file(
        file: &mut std::fs::File,
        output_file_name: &OsStr,
        wasmer_args: &[impl AsRef<str>],
    ) -> std::io::Result<()> {
        writeln!(file, "#! /bin/sh")?;
        writeln!(
            file,
            r#"SCRIPT_DIR=$(cd -- "$(dirname -- "$(realpath "$0" )" )" && pwd)"#
        )?;
        write!(file, "wasmer run ")?;
        for arg in wasmer_args {
            write!(file, r#""{}" "#, arg.as_ref())?;
        }
        // TODO: this fails for non-UTF8 paths
        writeln!(
            file,
            r#""$SCRIPT_DIR/{}" -- "$@""#,
            output_file_name.display()
        )?;

        Ok(())
    }

    let (script_path, output_file_name) = shell_script_path(state)?;

    tracing::info!("Generating shell script at {}", script_path.display());

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&script_path)
        .context("Failed to open shell script file")?;

    if state.user_settings.shell_script_wasmer_args.is_empty() {
        write_file(
            &mut file,
            &output_file_name,
            &[
                "--forward-host-env",
                "--net",
                "--volume",
                "$SCRIPT_DIR:$SCRIPT_DIR",
                "--cwd",
                "$SCRIPT_DIR",
            ],
        )
    } else {
        write_file(
            &mut file,
            &output_file_name,
            &state.user_settings.shell_script_wasmer_args,
        )
    }
    .context("Failed to write to shell script")?;

    file.flush().context("Failed to flush script file")?;
    drop(file);

    #[cfg(unix)]
    {
        let mut perms = std::fs::metadata(&script_path)
            .context("Failed to stat script file")?
            .permissions();
        perms.set_mode(perms.mode() | 0o110);
        std::fs::set_permissions(&script_path, perms)
            .context("Failed to set executable permissions for script file")?;
    }

    Ok(())
}

pub fn run_command(mut command: Command) -> Result<()> {
    tracing::debug!("Executing build command: {command:?}");

    let status = command
        .status()
        .with_context(|| format!("Failed to run command: {command:?}"))?;
    if !status.success() {
        bail!("Command failed with status: {status}; the command was: {command:?}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UserSettings;
    use std::{fs, path::PathBuf};
    use tempfile::TempDir;

    #[test]
    fn test_sysroot_prefix() {
        let mut us = UserSettings {
            sysroot_prefix: PathBuf::from("/xxx"),
            ..Default::default()
        };
        assert_eq!(us.wasm_exceptions, WasmExceptionStyle::Exnref);
        assert_eq!(
            us.sysroot_location().unwrap(),
            PathBuf::from("/xxx/sysroot-exnref-eh")
        );

        us.wasm_exceptions = WasmExceptionStyle::Legacy;

        assert_eq!(
            us.sysroot_location().unwrap(),
            PathBuf::from("/xxx/sysroot-eh")
        );

        us.wasm_exceptions = WasmExceptionStyle::Off;
        assert_eq!(
            us.sysroot_location().unwrap(),
            PathBuf::from("/xxx/sysroot")
        );

        us.pic = true;
        us.wasm_exceptions = WasmExceptionStyle::Exnref;
        assert_eq!(
            us.sysroot_location().unwrap(),
            PathBuf::from("/xxx/sysroot-exnref-ehpic")
        );

        us.pic = true;
        us.wasm_exceptions = WasmExceptionStyle::Legacy;
        assert_eq!(
            us.sysroot_location().unwrap(),
            PathBuf::from("/xxx/sysroot-ehpic")
        );

        us.pic = true;
        us.wasm_exceptions = WasmExceptionStyle::Off;
        assert!(us.sysroot_location().is_err());

        us.sysroot_location = Some(PathBuf::from("/yyy"));
        assert_eq!(us.sysroot_location().unwrap(), PathBuf::from("/yyy"));

        // Hopefully, you don't have a /yyy folder on your system...
        assert!(us.ensure_sysroot_location().is_err());
    }

    #[test]
    fn test_output_path_without_shell_script() {
        let us = UserSettings {
            generate_shell_script: false,
            ..Default::default()
        };
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: Some(PathBuf::from("test_output")),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        let result = output_path(&state).unwrap();
        assert_eq!(result, PathBuf::from("test_output"));
    }

    #[test]
    fn test_output_path_with_shell_script_no_wasm_extension() {
        let us = UserSettings {
            generate_shell_script: true,
            ..Default::default()
        };
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: Some(PathBuf::from("myprogram")),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        let result = output_path(&state).unwrap();
        assert_eq!(result, PathBuf::from("myprogram.wasm"));
    }

    #[test]
    fn test_output_path_with_shell_script_existing_wasm_extension() {
        let us = UserSettings {
            generate_shell_script: true,
            ..Default::default()
        };
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: Some(PathBuf::from("myprogram.wasm")),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        let result = output_path(&state).unwrap();
        assert_eq!(result, PathBuf::from("myprogram.wasm"));
    }

    #[test]
    fn test_output_path_with_shell_script_default_output() {
        let mut us = UserSettings {
            generate_shell_script: true,
            ..Default::default()
        };
        us.module_kind = Some(ModuleKind::StaticMain);
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: None,
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        let result = output_path(&state).unwrap();
        assert_eq!(result, PathBuf::from("a.out.wasm"));
    }

    #[test]
    fn test_shell_script_path_simple() {
        let us = UserSettings {
            generate_shell_script: true,
            ..Default::default()
        };
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: Some(PathBuf::from("myprogram")),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        let (script_path, output_file_name) = shell_script_path(&state).unwrap();
        assert_eq!(script_path, PathBuf::from("myprogram"));
        assert_eq!(output_file_name, OsString::from("myprogram.wasm"));
    }

    #[test]
    fn test_shell_script_path_with_directory() {
        let us = UserSettings {
            generate_shell_script: true,
            ..Default::default()
        };
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: Some(PathBuf::from("/path/to/output")),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        let (script_path, output_file_name) = shell_script_path(&state).unwrap();
        assert_eq!(script_path, PathBuf::from("/path/to/output"));
        assert_eq!(output_file_name, OsString::from("output.wasm"));
    }

    #[test]
    fn test_shell_script_path_with_wasm_extension() {
        let us = UserSettings {
            generate_shell_script: true,
            ..Default::default()
        };
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: Some(PathBuf::from("myprogram.wasm")),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        let (script_path, output_file_name) = shell_script_path(&state).unwrap();
        assert_eq!(script_path, PathBuf::from("myprogram"));
        assert_eq!(output_file_name, OsString::from("myprogram.wasm"));
    }

    #[test]
    fn test_generate_shell_script_default_args() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("testprog");

        let us = UserSettings {
            generate_shell_script: true,
            ..Default::default()
        };
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: Some(output_path.clone()),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        generate_shell_script(&state).unwrap();

        // Verify the script file was created
        assert!(output_path.exists());

        // Read and verify the script contents
        let script_content = fs::read_to_string(&output_path).unwrap();
        assert!(script_content.starts_with("#! /bin/sh"));
        assert!(
            script_content
                .contains("SCRIPT_DIR=$(cd -- \"$(dirname -- \"$(realpath \"$0\" )\" )\" && pwd)")
        );
        assert!(script_content.contains("wasmer run"));
        assert!(script_content.contains("--forward-host-env"));
        assert!(script_content.contains("--net"));
        assert!(script_content.contains(r#""--volume" "$SCRIPT_DIR:$SCRIPT_DIR""#));
        assert!(script_content.contains("--cwd"));
        assert!(script_content.contains("\"$SCRIPT_DIR/testprog.wasm\" -- \"$@\""));

        #[cfg(unix)]
        {
            // Verify the script is executable
            let metadata = fs::metadata(&output_path).unwrap();
            let permissions = metadata.permissions();
            assert!(
                permissions.mode() & 0o111 != 0,
                "Script should be executable"
            );
        }
    }

    #[test]
    fn test_generate_shell_script_custom_args() {
        let temp_dir = TempDir::new().unwrap();
        let output_path = temp_dir.path().join("testprog");

        let us = UserSettings {
            generate_shell_script: true,
            shell_script_wasmer_args: vec![
                "--custom-arg1".to_string(),
                "--custom-arg2".to_string(),
            ],
            ..Default::default()
        };
        let state = State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: true,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args: Vec::new(),
                compiler_inputs: Vec::new(),
                output: Some(output_path.clone()),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        generate_shell_script(&state).unwrap();

        // Verify the script file was created
        assert!(output_path.exists());

        // Read and verify the script contents
        let script_content = fs::read_to_string(&output_path).unwrap();
        assert!(script_content.starts_with("#! /bin/sh"));
        assert!(script_content.contains("wasmer run"));
        assert!(script_content.contains("--custom-arg1"));
        assert!(script_content.contains("--custom-arg2"));
        assert!(script_content.contains("\"$SCRIPT_DIR/testprog.wasm\" -- \"$@\""));

        // Should NOT contain default args
        assert!(!script_content.contains("--forward-host-env"));
        assert!(!script_content.contains("--net"));
    }

    // Needs host executables on PATH, which a WASIX test module has no way to
    // reach — and a failed spawn there aborts the process instead of returning
    // an error, so this can't be turned into a negative test either.
    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn test_run_command_success_and_failure() {
        // assume 'true' and 'false' are available on PATH
        run_command(Command::new("true")).unwrap();
        let err = run_command(Command::new("false")).unwrap_err();
        let msg = format!("{:?}", err);
        assert!(msg.contains("Command failed"));
    }

    #[test]
    fn test_should_discard_linker_flag() {
        let mut us = UserSettings {
            discard_unsupported_flags: true,
            ..Default::default()
        };
        let prepared = prepare_linker_args(
            vec![
                "--end-group".to_string(),
                "--start-group".to_string(),
                "--as-needed".to_string(),
                "--no-as-needed".to_string(),
                "-lmylib".to_string(),
                "--allow-shlib-undefined".to_string(),
                "--enable-new-dtags".to_string(),
                "--stats".to_string(),
                "--no-stats".to_string(),
                "--version-script=/path/to/script".to_string(),
                "--version-script".to_string(),
                "/path/to/script".to_string(),
                "--version-script,/path/to/script".to_string(),
                "--version-script=foo.txt".to_string(),
                "--export-dynamic".to_string(),
                "-o".to_string(),
                "--version-script=foo.txt".to_string(),
                "--end-group".to_string(),
            ],
            &mut us,
        )
        .unwrap();

        assert_eq!(
            prepared.linker_flags(),
            vec![
                "-lmylib".to_string(),
                "--version-script,/path/to/script".to_string(),
                "--export-dynamic".to_string(),
            ]
        );
        assert_eq!(
            prepared.output,
            Some(PathBuf::from("--version-script=foo.txt"))
        );
    }

    fn link_args_state(module_kind: ModuleKind, link_args: Vec<LinkToken>) -> State {
        let us = UserSettings {
            module_kind: Some(module_kind),
            ..Default::default()
        };
        State {
            user_settings: us,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: false,
                openmp: false,
                relocatable: false,
            },
            args: PreparedArgs {
                compiler_args: Vec::new(),
                link_args,
                compiler_inputs: Vec::new(),
                output: Some(PathBuf::from("out.wasm")),
            },
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        }
    }

    fn rendered_link_args(state: &State) -> Vec<String> {
        // Arbitrary sysroot paths; build_link_args does not touch the filesystem.
        build_link_args(
            state,
            Path::new("/sysroot/lib"),
            Path::new("/sysroot/lib/wasm32-wasi"),
        )
        .unwrap()
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect()
    }

    fn compiler_args_state(args: &[&str], cxx: bool) -> State {
        let mut user_settings = UserSettings::default();
        let (args, build_settings) = prepare_compiler_args(
            args.iter().map(|arg| (*arg).to_owned()),
            &mut user_settings,
            cxx,
        )
        .unwrap();
        State {
            user_settings,
            build_settings,
            args,
            cxx,
            temp_dir: PathBuf::from("/tmp"),
        }
    }

    #[test]
    fn test_dynamic_main_user_lib_emitted_after_whole_archive_block() {
        // Regression: for DynamicMain, wasixcc force-includes the sysroot libs via
        // its own --whole-archive block. A user -l naming the same archive must be
        // emitted AFTER --no-whole-archive, otherwise (with a referencing object
        // ahead of it) it lazily pulls a member the block also force-pulls, and
        // wasm-ld reports a duplicate symbol.
        let state = link_args_state(
            ModuleKind::DynamicMain,
            vec![
                LinkToken::Input(PathBuf::from("main.o")),
                LinkToken::Flag("-lwasi-emulated-process-clocks".to_string()),
            ],
        );
        let args = rendered_link_args(&state);

        let nwa = args
            .iter()
            .position(|a| a == "--no-whole-archive")
            .expect("DynamicMain must close its whole-archive block");
        // wasixcc still injects its own copy inside the block.
        let injected = args
            .iter()
            .position(|a| a == "-lwasi-emulated-process-clocks")
            .unwrap();
        let user = args
            .iter()
            .rposition(|a| a == "-lwasi-emulated-process-clocks")
            .unwrap();
        assert!(injected < nwa, "injected lib should sit inside the block");
        assert!(
            user > nwa,
            "user -l must follow --no-whole-archive, got {args:?}"
        );
    }

    #[test]
    fn test_openmp_links_runtime_for_shared_module() {
        let state = compiler_args_state(&["-fopenmp", "-shared", "ext.o", "-o", "out.wasm"], false);
        assert!(state.build_settings.openmp);
        let args = rendered_link_args(&state);

        for library in ["-lomp", "-lc++", "-lc++abi", "-lunwind"] {
            assert_eq!(
                args.iter().filter(|arg| arg.as_str() == library).count(),
                1,
                "OpenMP should link {library} once, got {args:?}"
            );
        }
    }

    #[test]
    fn test_openmp_cxx_executable_does_not_duplicate_cpp_runtime() {
        let mut state = link_args_state(
            ModuleKind::StaticMain,
            vec![LinkToken::Input(PathBuf::from("main.o"))],
        );
        state.build_settings.openmp = true;
        state.cxx = true;
        let args = rendered_link_args(&state);

        for library in ["-lomp", "-lc++", "-lc++abi", "-lunwind"] {
            assert_eq!(
                args.iter().filter(|arg| arg.as_str() == library).count(),
                1,
                "OpenMP C++ executables should link {library} once, got {args:?}"
            );
        }
    }

    #[test]
    fn test_no_openmp_leaves_runtime_out() {
        let state = link_args_state(
            ModuleKind::SharedLibrary,
            vec![LinkToken::Input(PathBuf::from("ext.o"))],
        );
        let args = rendered_link_args(&state);

        assert!(
            !args.iter().any(|arg| arg == "-lomp"),
            "libomp must not be linked without OpenMP, got {args:?}"
        );
    }

    #[test]
    fn test_user_lstdcxx_is_translated_to_libcxx() {
        // The sysroot has no libstdc++. A build system that links a vendored C++
        // dep itself passes the GNU name, and for a shared module wasixcc adds no
        // C++ runtime of its own, so an untranslated -lstdc++ fails the link.
        let state = link_args_state(
            ModuleKind::SharedLibrary,
            vec![
                LinkToken::Input(PathBuf::from("ext.o")),
                LinkToken::Flag("-lstdc++".to_string()),
            ],
        );
        let args = rendered_link_args(&state);

        assert!(
            !args.iter().any(|a| a == "-lstdc++"),
            "-lstdc++ must not reach wasm-ld, got {args:?}"
        );
        assert!(
            args.iter().any(|a| a == "-lc++") && args.iter().any(|a| a == "-lc++abi"),
            "-lstdc++ should become -lc++ -lc++abi, got {args:?}"
        );
    }

    #[test]
    fn test_nodefaultlibs_suppresses_injected_system_libraries() {
        let state = link_args_state(
            ModuleKind::DynamicMain,
            vec![
                LinkToken::Flag("-nodefaultlibs".to_string()),
                LinkToken::Flag("--whole-archive".to_string()),
                LinkToken::Flag("-lc".to_string()),
                LinkToken::Flag("--no-whole-archive".to_string()),
            ],
        );
        let args = rendered_link_args(&state);

        assert!(!args.iter().any(|arg| arg == "-nodefaultlibs"));
        assert_eq!(
            args.iter().filter(|arg| *arg == "-lc").count(),
            1,
            "only the user-supplied libc should remain: {args:?}"
        );
        assert!(!args.iter().any(|arg| arg == "-lwasi-emulated-getpid"));
    }

    #[test]
    fn test_nostartfiles_suppresses_injected_crt() {
        let state = link_args_state(
            ModuleKind::DynamicMain,
            vec![
                LinkToken::Flag("-nostartfiles".to_string()),
                LinkToken::Input(PathBuf::from("crt1-command.o")),
            ],
        );
        let args = rendered_link_args(&state);

        assert!(!args.iter().any(|arg| arg == "-nostartfiles"));
        assert!(args.iter().any(|arg| arg == "crt1-command.o"));
        assert!(
            !args
                .iter()
                .any(|arg| arg == "/sysroot/lib/wasm32-wasi/crt1.o"),
            "wasixcc must not add its crt when the caller supplied one: {args:?}"
        );
    }

    #[test]
    fn test_include_cpp_symbols_retains_the_whole_cxx_runtime() {
        let whole_archived = |module_kind, lib| {
            let mut state = link_args_state(module_kind, Vec::new());
            state.user_settings.include_cpp_symbols = true;
            let args = rendered_link_args(&state);
            let mut whole = false;
            for arg in &args {
                match arg.as_str() {
                    "--whole-archive" => whole = true,
                    "--no-whole-archive" => whole = false,
                    other if other == lib => return whole,
                    _ => {}
                }
            }
            panic!("{lib} missing from link args: {args:?}");
        };

        for lib in ["-lc++", "-lc++abi", "-lunwind"] {
            assert!(
                whole_archived(ModuleKind::DynamicMain, lib),
                "a dynamic main must retain all of {lib} for its side modules to resolve"
            );
            assert!(
                !whole_archived(ModuleKind::StaticMain, lib),
                "a static main loads no side modules and takes only what it references"
            );
        }
    }

    #[test]
    fn test_user_whole_archive_bracket_contiguous_in_link_args() {
        // A user --whole-archive <archive> --no-whole-archive must reach wasm-ld
        // contiguous so the archive is bracketed. wasixcc injects no whole-archive
        // block for SharedLibrary, so nothing splits the stream.
        let state = link_args_state(
            ModuleKind::SharedLibrary,
            vec![
                LinkToken::Flag("--whole-archive".to_string()),
                LinkToken::Input(PathBuf::from("libtest.a")),
                LinkToken::Flag("--no-whole-archive".to_string()),
            ],
        );
        let args = rendered_link_args(&state);

        let wa = args.iter().position(|a| a == "--whole-archive").unwrap();
        assert_eq!(
            &args[wa..wa + 3],
            &["--whole-archive", "libtest.a", "--no-whole-archive"]
        );
    }

    fn rendered_compile_args(state: &State) -> Vec<String> {
        build_compile_args(state, Path::new("/sysroot"))
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    // Pins the full v1 (wasm32-wasi) compile command line, so changes made for
    // other targets can't silently alter it.
    #[test]
    fn test_v1_compile_args_snapshot() {
        let state = compiler_args_state(&["-O2", "-g", "-DFOO=1", "in.c", "-o", "out"], false);
        assert_eq!(
            rendered_compile_args(&state),
            [
                "--sysroot",
                "/sysroot",
                "--target=wasm32-wasi",
                "-c",
                "-matomics",
                "-mbulk-memory",
                "-mmutable-globals",
                "-pthread",
                "-mthread-model",
                "posix",
                "-fno-trapping-math",
                "-D_WASI_EMULATED_MMAN",
                "-D_WASI_EMULATED_SIGNAL",
                "-D_WASI_EMULATED_PROCESS_CLOCKS",
                "-fwasm-exceptions",
                "-mllvm",
                "--wasm-enable-eh",
                "-mllvm",
                "--wasm-enable-sjlj",
                "-mllvm",
                "--wasm-use-legacy-eh=false",
                "-ftls-model=local-exec",
                "-g2",
                "-msimd128",
                "-mrelaxed-simd",
                "-mextended-const",
                "-O2",
                "-g",
                "-DFOO=1",
            ]
        );

        let state = compiler_args_state(&["-fno-exceptions", "-fPIC", "in.c"], false);
        assert_eq!(
            rendered_compile_args(&state),
            [
                "--sysroot",
                "/sysroot",
                "--target=wasm32-wasi",
                "-c",
                "-matomics",
                "-mbulk-memory",
                "-mmutable-globals",
                "-pthread",
                "-mthread-model",
                "posix",
                "-fno-trapping-math",
                "-D_WASI_EMULATED_MMAN",
                "-D_WASI_EMULATED_SIGNAL",
                "-D_WASI_EMULATED_PROCESS_CLOCKS",
                "-fno-exceptions",
                "-fPIC",
                "-ftls-model=global-dynamic",
                "-fvisibility=default",
                "-msimd128",
                "-mrelaxed-simd",
                "-mextended-const",
                "-fno-exceptions",
                "-fPIC",
            ]
        );
    }

    // Pins the full v1 (wasm32-wasi) wasm-ld command line for a static main.
    #[test]
    fn test_v1_static_main_link_args_snapshot() {
        let state = link_args_state(
            ModuleKind::StaticMain,
            vec![
                LinkToken::Input(PathBuf::from("main.o")),
                LinkToken::Flag("-lfoo".to_string()),
            ],
        );
        assert_eq!(
            rendered_link_args(&state),
            [
                "--extra-features=atomics",
                "--extra-features=bulk-memory",
                "--extra-features=mutable-globals",
                "--shared-memory",
                "--max-memory=4294967296",
                "--import-memory",
                "--export-dynamic",
                "--export=__wasm_call_ctors",
                "--no-demangle",
                "-mllvm",
                "--wasm-enable-eh",
                "-mllvm",
                "--wasm-enable-sjlj",
                "-mllvm",
                "--wasm-use-legacy-eh=false",
                "-mllvm",
                "--exception-model=wasm",
                "--export=__wasm_init_tls",
                "--export=__wasm_signal",
                "--export=__tls_size",
                "--export=__tls_align",
                "--export=__tls_base",
                "--export-if-defined=__indirect_function_table",
                "--export-if-defined=__stack_pointer",
                "--export-if-defined=__heap_base",
                "--export-if-defined=__data_end",
                "-L/sysroot/lib",
                "-L/sysroot/lib/wasm32-wasi",
                "-lwasi-emulated-getpid",
                "-lwasi-emulated-mman",
                "-lwasi-emulated-process-clocks",
                "-lc",
                "-lresolv",
                "-lrt",
                "-lm",
                "-lpthread",
                "-lutil",
                "-lclang_rt.builtins-wasm32",
                "-z",
                "stack-size=8388608",
                "main.o",
                "-lfoo",
                "/sysroot/lib/wasm32-wasi/crt1.o",
                "-o",
                "out.wasm",
            ]
        );
    }

    fn v2_settings() -> UserSettings {
        let mut user_settings = UserSettings::default();
        user_settings.set_target(Target::WasixV2);
        user_settings
    }

    fn compiler_args_state_v2(args: &[&str], cxx: bool) -> State {
        let mut user_settings = v2_settings();
        let (args, build_settings) = prepare_compiler_args(
            args.iter().map(|arg| (*arg).to_owned()),
            &mut user_settings,
            cxx,
        )
        .unwrap();
        State {
            user_settings,
            build_settings,
            args,
            cxx,
            temp_dir: PathBuf::from("/tmp"),
        }
    }

    // A v2 sysroot with just the libraries the link step checks for.
    fn fake_v2_sysroot(with_cxx: bool) -> TempDir {
        let sysroot = TempDir::new().unwrap();
        let lib_dir = sysroot.path().join(V2_SYSROOT_LIB_DIR);
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(lib_dir.join(V2_BUILTINS_LIB), "").unwrap();
        if with_cxx {
            fs::write(lib_dir.join("libc++.a"), "").unwrap();
        }
        sysroot
    }

    fn rendered_link_args_v2(state: &State, sysroot: &Path) -> Result<Vec<String>> {
        let export_args: &[OsString] = match state.user_settings.module_kind() {
            ModuleKind::DynamicMain => &["-Wl,@/exports".into()],
            _ => &[],
        };
        Ok(build_link_args_v2(
            state,
            sysroot,
            Path::new("/llvm/bin/wasm-ld"),
            export_args,
            &output_path(state)?,
        )?
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect())
    }

    #[test]
    fn test_v2_compile_args() {
        let state = compiler_args_state_v2(&["-O2", "-g", "-DFOO=1", "in.c", "-o", "out"], false);
        assert_eq!(
            rendered_compile_args(&state),
            [
                "--target=wasm32-wasixv2",
                "--no-default-config",
                "--sysroot=/sysroot",
                "-c",
                "-O2",
                "-g",
                "-DFOO=1",
            ]
        );
    }

    #[test]
    fn test_v2_compile_args_from_target_flag() {
        let mut user_settings = UserSettings::default();
        let (args, build_settings) = prepare_compiler_args(
            ["--target=wasm32-wasixv2", "-Wall", "in.c"].map(str::to_owned),
            &mut user_settings,
            false,
        )
        .unwrap();
        let state = State {
            user_settings,
            build_settings,
            args,
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };
        assert_eq!(
            rendered_compile_args(&state),
            [
                "--target=wasm32-wasixv2",
                "--no-default-config",
                "--sysroot=/sysroot",
                "-c",
                "-Wall",
            ]
        );
    }

    #[test]
    fn test_v2_no_exceptions_keeps_sjlj() {
        let sjlj = [
            "-mllvm",
            "-wasm-enable-sjlj",
            "-mllvm",
            "-wasm-use-legacy-eh=false",
        ];
        let has_sjlj = |args: &[&str]| {
            let rendered = rendered_compile_args(&compiler_args_state_v2(args, true));
            rendered.windows(sjlj.len()).any(|window| window == sjlj)
        };

        assert!(has_sjlj(&["-fno-exceptions", "in.cpp"]));
        assert!(has_sjlj(&["-fexceptions", "-fno-exceptions", "in.cpp"]));
        // The driver default already covers these.
        assert!(!has_sjlj(&["in.cpp"]));
        assert!(!has_sjlj(&["-fno-exceptions", "-fexceptions", "in.cpp"]));
        // -fwasm-exceptions is discarded, so the driver default applies.
        assert!(!has_sjlj(&["-fwasm-exceptions", "in.cpp"]));
        // Explicit wasm EH choices are the user's.
        assert!(!has_sjlj(&[
            "-fno-exceptions",
            "-mno-exception-handling",
            "in.cpp"
        ]));
        assert!(!has_sjlj(&[
            "-fno-exceptions",
            "-mllvm",
            "--wasm-enable-sjlj",
            "in.cpp"
        ]));
    }

    #[test]
    fn test_v2_link_args() {
        let sysroot = fake_v2_sysroot(false);
        let mut user_settings = v2_settings();
        let args = prepare_linker_args(
            [
                "main.o",
                "--whole-archive",
                "libfoo.a",
                "--no-whole-archive",
                "-L/libs",
                "-lbar",
                "-z",
                "stack-size=65536",
                "--export=a,b",
                "-o",
                "out.wasm",
            ]
            .map(str::to_owned),
            &mut user_settings,
        )
        .unwrap();
        let state = State {
            user_settings,
            build_settings: BuildSettings {
                opt_level: OptLevel::O0,
                debug_level: DebugLevel::G0,
                use_wasm_opt: false,
                openmp: false,
                relocatable: false,
            },
            args,
            cxx: false,
            temp_dir: PathBuf::from("/tmp"),
        };

        let sysroot_arg = format!("--sysroot={}", sysroot.path().display());
        let builtins = sysroot
            .path()
            .join(V2_SYSROOT_LIB_DIR)
            .join(V2_BUILTINS_LIB)
            .display()
            .to_string();
        assert_eq!(
            rendered_link_args_v2(&state, sysroot.path()).unwrap(),
            [
                "--target=wasm32-wasixv2",
                "--no-default-config",
                &sysroot_arg,
                "-fuse-ld=/llvm/bin/wasm-ld",
                "-Xlinker",
                "-mllvm",
                "-Xlinker",
                "--exception-model=wasm",
                "-nodefaultlibs",
                "-Xlinker",
                "-z",
                "-Xlinker",
                "stack-size=8388608",
                "-Xlinker",
                "--table-base=3",
                "-Xlinker",
                "main.o",
                "-Xlinker",
                "--whole-archive",
                "-Xlinker",
                "libfoo.a",
                "-Xlinker",
                "--no-whole-archive",
                "-L/libs",
                "-Xlinker",
                "-lbar",
                "-Xlinker",
                "-z",
                "-Xlinker",
                "stack-size=65536",
                "-Xlinker",
                "--export=a,b",
                "-lpthread",
                "-lc",
                &builtins,
                "-o",
                "out.wasm",
            ]
        );
    }

    #[test]
    fn test_v2_link_args_from_compiler_driver_flags() {
        let sysroot = fake_v2_sysroot(false);
        let mut state = compiler_args_state_v2(
            &[
                "-Wl,--whole-archive,libfoo.a,--no-whole-archive",
                "-nostartfiles",
                "-lstdc++",
                "in.c",
            ],
            false,
        );
        state
            .args
            .link_args
            .push(LinkToken::Input(PathBuf::from("/tmp/in.c.0.o")));
        let args = rendered_link_args_v2(&state, sysroot.path()).unwrap();

        let wa = args.iter().position(|a| a == "--whole-archive").unwrap();
        assert_eq!(
            &args[wa..wa + 5],
            [
                "--whole-archive",
                "-Xlinker",
                "libfoo.a",
                "-Xlinker",
                "--no-whole-archive"
            ]
        );
        assert!(args.iter().any(|a| a == "-nostartfiles"));
        assert!(!args.iter().any(|a| a == "-lstdc++"));
        assert!(args.iter().any(|a| a == "-lc++"));
        // Compiled objects follow the user's link tokens; the default
        // libraries come last.
        let obj = args.iter().position(|a| a == "/tmp/in.c.0.o").unwrap();
        let libc = args.iter().position(|a| a == "-lc").unwrap();
        assert!(wa < obj && obj < libc, "{args:?}");
        assert_eq!(args[args.len() - 2], "-o");
        assert_eq!(args[args.len() - 1], "a.out");
    }

    // wasixcc knows some of the linker's options that take a value. The value of another
    // one looks like an input, and has to stay with its option all the same.
    #[test]
    fn test_v2_linker_options_with_separate_values() {
        let sysroot = fake_v2_sysroot(false);
        for words in [
            ["-soname", "libx.so"],
            ["-h", "libx.so"],
            ["-u", "name"],
            ["-e", "start"],
            ["-Map", "out.map"],
            ["--defsym", "a=b"],
            ["--dynamic-list", "x.list"],
            ["--export-dynamic-symbol", "name"],
            ["--export-dynamic-symbol-list", "x.list"],
            ["--soname", "libx.so"],
            ["--undefined", "name"],
        ] {
            let joined = format!("-Wl,{},{}", words[0], words[1]);
            for user in [
                &["-shared", &joined, "in.o"][..],
                &[
                    "-shared", "-Xlinker", words[0], "-Xlinker", words[1], "in.o",
                ],
            ] {
                let args =
                    rendered_link_args_v2(&compiler_args_state_v2(user, false), sysroot.path())
                        .unwrap();
                let expected = ["-Xlinker", words[0], "-Xlinker", words[1]];
                assert!(args.windows(4).any(|a| a == expected), "{user:?}: {args:?}");
                assert_eq!(args.iter().filter(|a| *a == words[1]).count(), 1);
            }
        }
    }

    #[test]
    fn test_v2_nodefaultlibs_leaves_libraries_to_the_user() {
        // No builtins in this sysroot: they are not needed either.
        let sysroot = TempDir::new().unwrap();
        let state = compiler_args_state_v2(&["-nodefaultlibs", "main.o", "-lc"], false);
        let args = rendered_link_args_v2(&state, sysroot.path()).unwrap();
        assert_eq!(args.iter().filter(|a| *a == "-nodefaultlibs").count(), 1);
        assert!(!args.iter().any(|a| a == "-lpthread"));
        assert!(!args.iter().any(|a| a.ends_with(V2_BUILTINS_LIB)));
    }

    #[test]
    fn test_v2_link_requires_builtins_and_libcxx() {
        let empty = TempDir::new().unwrap();
        let state = compiler_args_state_v2(&["main.o"], false);
        let err = rendered_link_args_v2(&state, empty.path()).unwrap_err();
        assert!(format!("{err}").contains(V2_BUILTINS_LIB), "{err}");

        // C++ needs libc++, which a C-only sysroot does not have.
        let c_only = fake_v2_sysroot(false);
        let state = compiler_args_state_v2(&["main.o"], true);
        let err = rendered_link_args_v2(&state, c_only.path()).unwrap_err();
        assert!(format!("{err}").contains("has no libc++"), "{err}");

        let with_cxx = fake_v2_sysroot(true);
        let args = rendered_link_args_v2(&state, with_cxx.path()).unwrap();
        let cxx = args.iter().position(|a| a == "-lc++").unwrap();
        let libc = args.iter().position(|a| a == "-lc").unwrap();
        assert!(cxx < libc);
    }

    #[test]
    fn test_v2_asyncify_refuses_only_dynamic_linking() {
        let check = |state: &State| check_v2_supported(&state.user_settings, &state.build_settings);

        assert!(check(&compiler_args_state_v2(&["in.c"], false)).is_ok());
        assert!(check(&compiler_args_state_v2(&["-c", "-fPIC", "in.c"], false)).is_ok());

        for args in [
            &["-shared", "in.c"][..],
            &["-pie", "in.c"],
            &["-Wl,-shared", "in.c"],
        ] {
            assert!(
                check(&compiler_args_state_v2(args, false)).is_ok(),
                "{args:?}"
            );
        }

        // The asyncify configuration only refuses what needs dynamic linking.
        let asyncify = |settings: &[&str], args: &[&str]| {
            let settings: Vec<String> = ["TARGET=wasm32-wasixv2", "WASM_EXCEPTIONS=no"]
                .iter()
                .chain(settings)
                .map(|setting| setting.to_string())
                .collect();
            let mut user_settings =
                crate::args::gather_user_settings(&settings, &Default::default()).unwrap();
            let args = args.iter().map(|arg| arg.to_string());
            let (args, build_settings) =
                prepare_compiler_args(args, &mut user_settings, false).unwrap();
            check_v2_supported(&user_settings, &build_settings)?;
            anyhow::Ok(State {
                user_settings,
                build_settings,
                args,
                cxx: false,
                temp_dir: PathBuf::from("."),
            })
        };
        let root = fake_v2_sysroot(false);
        for (settings, args) in [
            (&[][..], &["-fPIC", "-c", "in.c"][..]),
            (&["PIC=yes"], &["-c", "in.c"]),
            (&["PIC=yes"], &["-r", "in.o"]),
            (&[], &["-fPIC", "in.c"]),
            (&[], &["-fPIE", "-pie", "in.c"]),
            (&[], &["-Wl,-pie", "in.c"]),
        ] {
            let state = asyncify(settings, args).unwrap();
            assert!(
                state
                    .user_settings
                    .sysroot_location()
                    .unwrap()
                    .ends_with("sysroot-wasixv2-asyncify")
            );
            let compile = rendered_compile_args(&state);
            let last = compile
                .iter()
                .rfind(|arg| arg.to_lowercase().contains("pic"));
            assert_eq!(last.unwrap(), "-fno-PIC", "{args:?}: {compile:?}");
            if state.user_settings.module_kind() == ModuleKind::StaticMain {
                let link = rendered_link_args_v2(&state, root.path()).unwrap();
                assert!(!link.iter().any(|arg| arg == "-pie"), "{args:?}: {link:?}");
            }
        }
        for (settings, args) in [
            (&[][..], &["-shared", "in.c"][..]),
            (&[], &["-fPIC", "-shared", "in.o"]),
            (&["PIC=yes"], &["in.c"]),
            (&["MODULE_KIND=dynamic-main"], &["in.c"]),
        ] {
            let error = asyncify(settings, args).err().unwrap().to_string();
            assert!(error.contains("no dynamic linking"), "{args:?}: {error}");
        }
    }

    #[test]
    fn test_v2_openmp_links_libomp() {
        let root = fake_v2_sysroot(true);
        for args in [
            &["-fopenmp", "-L/omp", "in.o"][..],
            &["-fopenmp", "-pie", "in.o"],
        ] {
            let link = rendered_link_args_v2(&compiler_args_state_v2(args, false), root.path());
            let link = link.unwrap();
            let position = |name: &str| link.iter().position(|arg| arg == name).unwrap();
            assert!(position("-lomp") < position("-lc++"), "{link:?}");
        }
        let side = compiler_args_state_v2(&["-fopenmp", "-shared", "in.o"], false);
        let link = rendered_link_args_v2(&side, root.path()).unwrap();
        assert!(link.iter().any(|arg| arg == "-lomp"));
        assert!(!link.iter().any(|arg| arg == "-lc++"));
    }

    #[test]
    fn test_v2_native_pic_main_and_side_contract() {
        let root = fake_v2_sysroot(false);
        let main = compiler_args_state_v2(&["-pie", "main.o"], false);
        assert!(main.user_settings.pic);
        let flags = rendered_link_args_v2(&main, root.path()).unwrap();
        for flag in [
            "--experimental-pic",
            "-pie",
            "--export-if-defined=__indirect_function_table",
            "-Wl,@/exports",
            "--whole-archive",
            "--export-if-defined=__c_longjmp",
        ] {
            assert!(flags.iter().any(|f| f == flag), "{flag}: {flags:?}");
        }
        assert!(!flags.iter().any(|f| f == "--table-base=3"
            || f == "--export-table"
            || f == "--export-all"
            || f == "--export-dynamic"));
        // A C++ main has the whole C++ runtime for its side modules.
        let cxx_root = fake_v2_sysroot(true);
        let cxx = compiler_args_state_v2(&["-pie", "main.o"], true);
        let flags = rendered_link_args_v2(&cxx, cxx_root.path()).unwrap();
        let runtime = flags.iter().position(|f| f == "-lc++").unwrap();
        assert_eq!(flags[runtime - 1], "--whole-archive");
        assert_eq!(flags[runtime + 1], "-lc++abi");
        assert_eq!(flags[runtime + 3], "--no-whole-archive");
        let side = compiler_args_state_v2(&["-shared", "plugin.o"], false);
        let flags = rendered_link_args_v2(&side, root.path()).unwrap();
        for flag in [
            "-nostartfiles",
            "-shared",
            "--unresolved-symbols=import-dynamic",
            "--export=__wasm_init_tls",
        ] {
            assert!(flags.iter().any(|f| f == flag), "{flag}: {flags:?}");
        }
        assert!(
            !flags
                .iter()
                .any(|f| f == "-lc" || f == "--table-base=3" || f == "-lc++")
        );
        // The main program does not export the compiler's helper functions.
        assert!(
            flags.iter().any(|f| f.ends_with(V2_BUILTINS_LIB)),
            "{flags:?}"
        );
        let bare = compiler_args_state_v2(&["-shared", "-nodefaultlibs", "plugin.o"], false);
        let flags = rendered_link_args_v2(&bare, Path::new("/empty")).unwrap();
        assert!(!flags.iter().any(|f| f.ends_with(V2_BUILTINS_LIB)));
        let compile = build_compile_args_v2(&side, Path::new("/p"));
        assert!(compile.iter().any(|f| f == "-fPIC"));
        assert!(compile.iter().any(|f| f == "-ftls-model=global-dynamic"));
        assert!(compile.iter().any(|f| f == "-fno-assume-unique-vtables"));
        let mut settings = main.user_settings;
        settings.sysroot_prefix = PathBuf::from("/p");
        settings.sysroot_location = None;
        assert_eq!(
            settings.sysroot_location().unwrap(),
            PathBuf::from("/p/sysroot-wasixv2-ehpic")
        );
        settings.wasm_exceptions = WasmExceptionStyle::Off;
        assert!(check_v2_supported(&settings, &main.build_settings).is_err());
    }

    #[test]
    fn test_v2_rdynamic() {
        let sysroot = fake_v2_sysroot(false);
        for (args, everything) in [
            (&["-pie", "in.o"][..], false),
            (&["-pie", "-rdynamic", "in.o"], true),
            (&["-pie", "-Wl,--export-dynamic", "in.o"], true),
            (&["-pie", "-Xlinker", "-export-dynamic", "in.o"], true),
            (&["-pie", "-Wl,--export-all", "in.o"], true),
        ] {
            let state = compiler_args_state_v2(args, false);
            assert_eq!(
                exports_everything(&state.args.link_args),
                everything,
                "{args:?}"
            );
            // The driver does not know the flag.
            let args = rendered_link_args_v2(&state, sysroot.path()).unwrap();
            assert!(!args.iter().any(|a| a == "-rdynamic"));
        }

        let state = compiler_args_state_v2(&["-r", "-rdynamic", "in.o"], false);
        let args = build_relocatable_link_args_v2(&state).unwrap();
        assert!(!args.iter().any(|a| a == "-rdynamic"));
    }

    #[test]
    fn test_v2_runtime_symbols() {
        // The index of `llvm-ar rcs libc.a a.o` with two symbols.
        let archive = |symbols: &[&str]| {
            let mut index = (symbols.len() as u32).to_be_bytes().to_vec();
            index.resize(4 + 4 * symbols.len(), 0);
            for symbol in symbols {
                index.extend(symbol.bytes().chain([0]));
            }
            index.resize(index.len().next_multiple_of(2), 0);
            let header = format!(
                "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                "/",
                0,
                0,
                0,
                0,
                index.len()
            );
            [b"!<arch>\n", header.as_bytes(), &index, b"a.o/ ..."].concat()
        };
        let sysroot = fake_v2_sysroot(false);
        let lib_dir = sysroot.path().join(V2_SYSROOT_LIB_DIR);
        // Every module has its own main, _init and compiler helpers.
        let libc = ["__main_argc_argv", "_init", "free", "__muloti4", "malloc"];
        fs::write(lib_dir.join("libc.a"), archive(&libc)).unwrap();
        fs::write(lib_dir.join("libc++.a"), archive(&["_ZdlPv"])).unwrap();
        fs::write(lib_dir.join("libother.a"), archive(&["other"])).unwrap();
        assert!(
            v2_runtime_symbols(sysroot.path())
                .unwrap()
                .iter()
                .eq(["_ZdlPv", "free", "malloc"])
        );

        for broken in [
            &b""[..],
            b"!<arch>\n",
            b"!<arch>\na.o/",
            &archive(&["free"])[..70],
        ] {
            fs::write(lib_dir.join("libc.a"), broken).unwrap();
            assert!(v2_runtime_symbols(sysroot.path()).is_err());
        }
    }

    #[test]
    fn test_v2_module_symbols() {
        // Type and export sections; the exports are the functions f and free.
        let module = b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x07\x0c\x02\x01f\0\0\x04free\0\x01";
        assert!(
            module_exports(module)
                .unwrap()
                .into_iter()
                .eq(["f", "free"])
        );
        assert_eq!(module_exports(&module[..14]), Some(BTreeSet::new()));
        assert_eq!(module_symbol_imports(module), Some(BTreeSet::new()));
        for end in [0, 7, 13, 15, 20, module.len() - 1] {
            assert_eq!(module_exports(&module[..end]), None, "{end}");
        }
        assert!(!is_side_module(module));

        let import = |namespace: &str, name: &str, ty: &[u8]| {
            let mut import = vec![namespace.len() as u8];
            import.extend(namespace.bytes());
            import.push(name.len() as u8);
            import.extend(name.bytes());
            import.extend(ty);
            import
        };
        let imports = [
            import("env", "memory", &[2, 3, 1, 0x80, 0x80, 4]),
            import("env", "table", &[1, 0x70, 0, 1]),
            import("env", "__stack_pointer", &[3, 0x7f, 1]),
            import("env", "__cpp_exception", &[4, 0, 0]),
            import("env", "function", &[0, 0]),
            import("GOT.func", "address", &[3, 0x7f, 1]),
            import("GOT.mem", "variable", &[3, 0x7f, 1]),
            import("wasix_v2", "syscall", &[0, 0]),
        ];
        let contents = [&[imports.len() as u8][..], &imports.concat()].concat();
        // The section is longer than 127 bytes.
        let size = [contents.len() as u8 | 0x80, (contents.len() >> 7) as u8];
        let module = [
            &b"\0asm\x01\0\0\0\0\x09\x08dylink.0\x02"[..],
            &size,
            &contents,
        ]
        .concat();
        assert!(is_side_module(&module));
        assert!(
            module_symbol_imports(&module)
                .unwrap()
                .into_iter()
                .eq(["address", "function", "variable"])
        );
        assert_eq!(module_symbol_imports(&module[..module.len() - 1]), None);
    }

    #[test]
    fn test_link_symbolic() {
        let symbolic = |args: Vec<String>| args.iter().any(|a| a.starts_with("-Bsymbolic"));
        let sysroot = fake_v2_sysroot(false);
        // -Bsymbolic-functions is what the host does anyway.
        let args = ["-shared", "-Wl,-Bsymbolic-functions", "in.o"];
        let mut state = compiler_args_state_v2(&args, false);
        for (setting, expected) in [(None, false), (Some(false), false), (Some(true), true)] {
            state.user_settings.link_symbolic = setting;
            let args = rendered_link_args_v2(&state, sysroot.path()).unwrap();
            assert_eq!(symbolic(args), expected);
        }
        // v1 keeps its default.
        let mut state = compiler_args_state(&["-shared", "in.o"], false);
        for (setting, symbolic) in [(None, true), (Some(false), false), (Some(true), true)] {
            state.user_settings.link_symbolic = setting;
            let args = build_link_args(&state, Path::new("/l"), Path::new("/l/w")).unwrap();
            assert_eq!(args.iter().any(|a| a == "-Bsymbolic"), symbolic);
        }
    }

    #[test]
    fn test_v2_libraries_of_the_main_program() {
        let sysroot = fake_v2_sysroot(true);
        let lib_dir = sysroot.path().join(V2_SYSROOT_LIB_DIR);
        let user = format!(
            "-lfoo -lc -l c -Wl,-l,c -Wl,--library=c -Wl,--library,c -l:libc.a -l :libc.a \
            {lib_dir}/libc.a {lib_dir}/../wasm32-wasixv2/libc++.a -lm -lcrypt -lstdc++ \
            -Wl,--library=stdc++ -lc++ -lc++abi -lunwind -lc-client -l:libfoo.a own/libc.a",
            lib_dir = lib_dir.display()
        );
        let libraries = |first: &[&str], cxx: bool| -> Vec<String> {
            let args: Vec<&str> = first.iter().copied().chain(user.split(' ')).collect();
            rendered_link_args_v2(&compiler_args_state_v2(&args, cxx), sysroot.path())
                .unwrap()
                .into_iter()
                .filter(|a| {
                    a.starts_with("-l")
                        || a.contains("library")
                        || a == "c"
                        || (a.ends_with(".a") && !a.ends_with(V2_BUILTINS_LIB))
                })
                .collect()
        };
        // Everything else stays, also what only looks like libc.
        let others = [
            "-lfoo",
            "-lm",
            "-lcrypt",
            "-lc-client",
            "-l:libfoo.a",
            "own/libc.a",
        ];
        // A side module has neither libc nor the C++ runtime.
        for args in [
            &["-shared", "in.o"][..],
            &["-shared", "-nodefaultlibs", "in.o"],
        ] {
            assert_eq!(libraries(args, true), others, "{args:?}");
        }
        // A dynamic main program has each once, whole.
        assert_eq!(
            libraries(&["-pie", "in.o"], true),
            [&others[..], &["-lc++", "-lc++abi", "-lpthread", "-lc"]].concat()
        );
        // A static one links on demand, and repeating a library is harmless.
        let mut state = compiler_args_state_v2(&["in.o", "-lc", "-lm"], false);
        state.user_settings.link_symbolic = Some(true);
        let args = rendered_link_args_v2(&state, sysroot.path()).unwrap();
        assert_eq!(args.iter().filter(|a| *a == "-lc").count(), 2);
        assert!(!args.iter().any(|a| a.starts_with("-Bsymbolic")));

        let exports_tags = |args: &[&str]| {
            rendered_link_args_v2(&compiler_args_state_v2(args, false), sysroot.path())
                .unwrap()
                .iter()
                .any(|a| a.contains("__c_longjmp") || a.contains("__cpp_exception"))
        };
        assert!(exports_tags(&["-pie", "in.o"]));
        assert!(!exports_tags(&["-shared", "in.o"]));
    }

    #[test]
    fn test_v2_user_visibility_wins_in_pic_builds() {
        let state = compiler_args_state_v2(&["-shared", "-fvisibility=hidden", "in.c"], false);
        let args = rendered_compile_args(&state);
        let default = args.iter().position(|a| a == "-fvisibility=default");
        let hidden = args.iter().position(|a| a == "-fvisibility=hidden");
        assert!(default < hidden, "{args:?}");
    }

    #[test]
    fn test_v2_relocatable_link_args() {
        for flag in ["-r", "-Wl,-r", "-Wl,--relocatable"] {
            let args = [flag, "-nostdlib", "-Wl,--whole-archive", "a.o", "b.a"];
            let mut state = compiler_args_state_v2(&args, false);
            assert!(state.build_settings.relocatable);
            assert!(!state.args.compiler_args.iter().any(|a| a == "-r"));
            state.args.output = Some(PathBuf::from("c.o"));

            let rendered = |state: &State| -> Vec<String> {
                build_relocatable_link_args_v2(state)
                    .unwrap()
                    .into_iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect()
            };
            let args = rendered(&state);
            assert_eq!(args[..3], ["-m", "wasm32", "-r"]);
            assert!(args.iter().any(|a| a == "--exception-model=wasm"));
            assert!(
                args.ends_with(&["--whole-archive", "a.o", "b.a", "-o", "c.o"].map(str::to_owned))
            );

            state.user_settings.wasm_exceptions = WasmExceptionStyle::Off;
            assert_eq!(
                rendered(&state),
                [
                    "-m",
                    "wasm32",
                    "-r",
                    "--whole-archive",
                    "a.o",
                    "b.a",
                    "-o",
                    "c.o"
                ]
            );
        }
    }

    #[test]
    fn test_v2_sysroot_has_to_fit() {
        let sysroot = fake_v2_sysroot(false);
        let info = sysroot.path().join("share/wasixv2/build-info.json");
        let check = |args: &[&str], exceptions: WasmExceptionStyle| {
            let mut settings = compiler_args_state_v2(args, false).user_settings;
            settings.wasm_exceptions = exceptions;
            settings.sysroot_location = Some(sysroot.path().to_owned());
            check_v2_sysroot(&settings).map_err(|error| error.to_string())
        };
        let eh = WasmExceptionStyle::Exnref;
        let asyncify = WasmExceptionStyle::Off;

        let error = check(&["in.c"], eh).unwrap_err();
        assert!(error.contains("is not a wasm32-wasixv2 sysroot"), "{error}");

        fs::create_dir_all(info.parent().unwrap()).unwrap();
        fs::write(&info, r#"{ "config": "eh" }"#).unwrap();
        let error = check(&["in.c"], eh).unwrap_err();
        assert!(error.contains("too old"), "{error}");

        // An older ABI, a newer one, and a configuration from later or missing.
        for (contents, problem, advice) in [
            (
                r#"{ "config": "eh", "import_module": "wasixv2" }"#,
                "imports of `wasixv2`",
                "build a current one",
            ),
            (
                r#"{ "config": "eh", "import_module": "wasix_v3" }"#,
                "imports of `wasix_v3`",
                "Update wasixcc",
            ),
            (
                r#"{ "config": "new", "import_module": "wasix_v2" }"#,
                "configuration `new`, which this wasixcc does not know",
                "Update wasixcc",
            ),
            (
                r#"{ "import_module": "wasix_v2" }"#,
                "does not name its build configuration",
                "build a current one",
            ),
        ] {
            fs::write(&info, contents).unwrap();
            let error = check(&["in.c"], eh).unwrap_err();
            assert!(error.contains(problem), "{error}");
            assert!(error.contains(advice), "{error}");
        }

        for (config, args, exceptions, fits) in [
            ("eh", &["in.c"][..], eh, true),
            ("eh", &["-fPIC", "-c", "in.c"], eh, true),
            ("eh", &["-pie", "in.c"], eh, false),
            ("eh", &["-shared", "in.c"], eh, false),
            ("eh", &["in.c"], asyncify, false),
            ("ehpic", &["in.c"], eh, true),
            ("ehpic", &["-shared", "in.c"], eh, true),
            ("asyncify", &["in.c"], asyncify, true),
            ("asyncify", &["-fPIC", "in.c"], asyncify, true),
            ("asyncify", &["-c", "in.c"], eh, false),
        ] {
            fs::write(
                &info,
                format!(r#"{{ "config": "{config}", "import_module": "{V2_IMPORT_MODULE}" }}"#),
            )
            .unwrap();
            let result = check(args, exceptions);
            assert_eq!(result.is_ok(), fits, "{config} {args:?}: {result:?}");
            if let Err(error) = result {
                assert!(
                    error.contains(&format!("configuration `{config}`")),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn test_v2_asyncify_configuration() {
        let mut user_settings = crate::args::gather_user_settings(
            &[
                "TARGET=wasm32-wasixv2".to_string(),
                "WASM_EXCEPTIONS=no".to_string(),
                "SYSROOT_PREFIX=/p".to_string(),
            ],
            &Default::default(),
        )
        .unwrap();
        assert_eq!(
            user_settings.sysroot_location().unwrap(),
            PathBuf::from("/p/sysroot-wasixv2-asyncify")
        );
        let (args, build_settings) = prepare_compiler_args(
            ["-fexceptions".to_string(), "in.c".to_string()],
            &mut user_settings,
            false,
        )
        .unwrap();
        check_v2_supported(&user_settings, &build_settings).unwrap();
        let state = State {
            user_settings,
            build_settings,
            args,
            cxx: false,
            temp_dir: PathBuf::from("."),
        };
        let args: Vec<String> =
            build_compile_args(&state, Path::new("/p/sysroot-wasixv2-asyncify"))
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
        // Exception handling stays off whatever the user passed before, and the
        // EH configuration's SjLj workaround does not apply.
        assert!(
            args.ends_with(&[
                "-fno-exceptions".to_string(),
                "-mno-exception-handling".to_string(),
                "-fno-PIC".to_string(),
            ]),
            "{args:?}"
        );
        assert!(
            !args.iter().any(|a| a.contains("wasm-enable-sjlj")),
            "{args:?}"
        );

        // LTO compiles in the linker, which has to know the same.
        let sysroot = fake_v2_sysroot(false);
        let link = rendered_link_args_v2(&state, sysroot.path()).unwrap();
        for flag in V2_ASYNCIFY_COMPILE_FLAGS {
            assert!(link.iter().any(|a| a == flag), "{flag}: {link:?}");
        }
        assert!(!link.iter().any(|a| a.contains("exception-model")));
        assert!(V2_ASYNCIFY_IMPORTS.contains(&format!("@{V2_IMPORT_MODULE}.clone,")));
    }

    #[test]
    fn test_wasm_opt_command_per_target() {
        let args_of = |state: &State| -> Option<Vec<String>> {
            build_wasm_opt_command(state).map(|command| {
                command
                    .get_args()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect()
            })
        };

        // Nothing to do for an unoptimized v2 module with exception handling:
        // -fno-exceptions alone does not pick the asyncify configuration.
        let mut state = compiler_args_state_v2(&["-fno-exceptions", "in.c"], false);
        assert_eq!(args_of(&state), None);

        state.build_settings.opt_level = OptLevel::O2;
        let args = args_of(&state).unwrap();
        assert_eq!(args[0], "-O2");
        assert!(
            !args
                .iter()
                .any(|a| a == "--asyncify" || a == "--emit-exnref")
        );
        for feature in WASM_OPT_ENABLED_FEATURES_V2 {
            assert!(args.iter().any(|a| a == feature), "{feature}: {args:?}");
        }

        // The v2 asyncify configuration instruments what reaches the imports
        // that unwind, before optimizing.
        let mut state = compiler_args_state_v2(&["in.c"], false);
        state.user_settings.wasm_exceptions = WasmExceptionStyle::Off;
        let args = args_of(&state).unwrap();
        assert_eq!(args[0], "--asyncify");
        assert_eq!(args[1], format!("--pass-arg={V2_ASYNCIFY_IMPORTS}"));
        assert_eq!(
            args[1],
            "--pass-arg=asyncify-imports@wasix_v2.clone,wasix_v2.clone3,wasix_v2.stack_save"
        );
        state.build_settings.opt_level = OptLevel::O2;
        assert_eq!(args_of(&state).unwrap()[2], "-O2");

        // v1 keeps its asyncify default and feature list.
        let state = compiler_args_state(&["-fno-exceptions", "in.c"], false);
        let args = args_of(&state).unwrap();
        assert_eq!(args[0], "--asyncify");
        assert_eq!(&args[2..], WASM_OPT_ENABLED_FEATURES);
    }

    #[test]
    fn test_missing_or_old_llvm_for_v2() {
        let tmp = TempDir::new().unwrap();
        let mut us = UserSettings {
            llvm_location: LlvmLocation::DefaultPath(tmp.path().to_path_buf()),
            ..Default::default()
        };
        // v1 falls back to a system LLVM.
        ensure_v2_llvm(&us).unwrap();

        us.target = Target::WasixV2;
        let error = ensure_v2_llvm(&us).unwrap_err().to_string();
        assert!(error.contains("No LLVM toolchain"), "{error}");
        assert!(error.contains("WASIXCC_TARGET=wasm32-wasi"), "{error}");

        fs::create_dir_all(tmp.path().join("bin")).unwrap();
        fs::create_dir_all(tmp.path().join("lib/clang/21")).unwrap();
        for location in [LlvmLocation::DefaultPath, LlvmLocation::UserProvided] {
            us.llvm_location = location(tmp.path().to_path_buf());
            let error = ensure_v2_llvm(&us).unwrap_err().to_string();
            assert!(error.contains("LLVM 21"), "{error}");
            // Archivers work with any LLVM.
            ensure_v2_llvm_exists(&us).unwrap();
        }

        fs::create_dir_all(tmp.path().join("lib/clang/22")).unwrap();
        ensure_v2_llvm(&us).unwrap();
    }

    #[test]
    fn test_missing_sysroot_names_the_download() {
        for (target, triple) in [
            (Target::Wasix, "wasm32-wasi"),
            (Target::WasixV2, "wasm32-wasixv2"),
        ] {
            let mut us = UserSettings {
                sysroot_prefix: PathBuf::from("/nonexistent"),
                ..Default::default()
            };
            us.set_target(target);
            let error = us.ensure_sysroot_location().unwrap_err().to_string();
            assert!(
                error.contains(&format!("No sysroot for {triple} ")),
                "{error}"
            );
            #[cfg(feature = "download")]
            assert!(
                error.contains(&format!("wasixccenv -sTARGET={triple} download-all")),
                "{error}"
            );
        }

        // Says why it is v1, if that was not asked for with TARGET.
        for (settings, chosen_by_arg) in [(vec![], true), (vec!["TARGET=v1".to_string()], false)] {
            let mut us = crate::args::gather_user_settings(&settings, &Default::default()).unwrap();
            us.sysroot_prefix = PathBuf::from("/nonexistent");
            us.select_target("wasm32-wasmer-wasi");
            let error = us.ensure_sysroot_location().unwrap_err().to_string();
            assert!(error.contains("No sysroot for wasm32-wasi "), "{error}");
            assert_eq!(
                error.contains("(selected by --target)"),
                chosen_by_arg,
                "{error}"
            );
        }
    }
}
