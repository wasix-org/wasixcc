#![cfg_attr(target_vendor = "wasmer", allow(unexpected_cfgs))]

use std::{collections::HashMap, path::PathBuf};

use anyhow::{Context, Result, bail};

use crate::compiler::{ModuleKind, WasmExceptionStyle};

// Builds without the `download` feature (i.e. the WASIX build) have no
// `wasixccenv download-*` commands to point at.
#[cfg(feature = "download")]
const LLVM_HINT: &str =
    "Use `wasixccenv -sTARGET=wasm32-wasi download-llvm` to download a compatible version.";
#[cfg(not(feature = "download"))]
const LLVM_HINT: &str = "Use -sLLVM_LOCATION to point at a compatible installation.";

#[cfg(feature = "download")]
const BINARYEN_HINT: &str = "Use `wasixccenv download-binaryen` to download a compatible version.";
#[cfg(not(feature = "download"))]
const BINARYEN_HINT: &str = "Use -sBINARYEN_LOCATION to point at a compatible installation.";

/// The platform wasixcc builds for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Target {
    /// WASIX v1: wasix-libc sysroots, compiled with `--target=wasm32-wasi`.
    Wasix,
    /// WASIX v2: the v2 sysroot and the `wasm32-wasixv2` clang target.
    #[default]
    WasixV2,
}

impl Target {
    /// The triple passed to clang.
    pub fn triple(self) -> &'static str {
        match self {
            Target::Wasix => "wasm32-wasi",
            Target::WasixV2 => "wasm32-wasixv2",
        }
    }

    pub fn is_v2(self) -> bool {
        matches!(self, Target::WasixV2)
    }

    /// Parse the value of the TARGET setting.
    fn from_setting(value: &str) -> Result<Self> {
        match value {
            "wasm32-wasi" | "wasix" | "v1" => Ok(Target::Wasix),
            "wasm32-wasixv2" | "wasm32-unknown-wasixv2" | "wasixv2" | "v2" => Ok(Target::WasixV2),
            _ => bail!(
                "Invalid value {value} for TARGET; expected wasm32-wasixv2 (WASIX v2, the \
                default) or wasm32-wasi (WASIX v1)"
            ),
        }
    }

    /// The target that a `--target`/`-target` value given to the compiler names: v2 for the
    /// v2 triples with any vendor, v1 for the WASI triples that v1 build systems pass, such as
    /// `wasm32-wasi`, `wasm32-wasmer-wasi` and `wasm32-wasip1`. Any other value is ignored.
    fn from_target_arg(value: &str) -> Option<Self> {
        let mut parts = value.strip_prefix("wasm32-")?.split('-');
        if parts.clone().any(|part| part == "wasixv2") {
            return Some(Target::WasixV2);
        }
        parts
            .any(|part| part.starts_with("wasi"))
            .then_some(Target::Wasix)
    }

    /// What to do if the toolchain of this target is missing.
    pub fn install_hint(self) -> String {
        #[cfg(feature = "download")]
        let hint = format!(
            "Install the toolchain with `wasixccenv -sTARGET={} download-all`.",
            self.triple()
        );
        #[cfg(not(feature = "download"))]
        let hint = "Point -sLLVM_LOCATION and -sSYSROOT_PREFIX at an installation.".to_string();
        match self {
            Target::Wasix => hint,
            Target::WasixV2 => format!(
                "{hint} WASIX v2 is the default; to build for WASIX v1, set \
                WASIXCC_TARGET=wasm32-wasi."
            ),
        }
    }

    fn default_llvm_dir(self) -> &'static str {
        match self {
            Target::Wasix => "llvm",
            // v2 needs the 22.x LLVM fork, which must not replace the 21.x
            // install v1 uses.
            Target::WasixV2 => "llvm-wasixv2",
        }
    }

    fn default_llvm_location(self) -> PathBuf {
        let dir = self.default_llvm_dir();
        std::env::home_dir()
            .map(|home| home.join(".wasixcc").join(dir))
            .unwrap_or_else(|| PathBuf::from("/lib/wasixcc").join(dir))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlvmLocation {
    UserProvided(PathBuf),
    DefaultPath(PathBuf),
}

impl LlvmLocation {
    pub fn get_tool_path(&self, tool: &str) -> PathBuf {
        match self {
            // Never override a user-provided path...
            Self::UserProvided(path) => path.join("bin").join(tool),

            // ... but a default path with fallbacks is generally acceptable.
            Self::DefaultPath(path) => {
                if path.join("bin").exists() {
                    path.join("bin").join(tool)
                } else {
                    // Default to running LLVM 21 binaries if the custom toolchain is not
                    // installed.
                    tracing::warn!(
                        default_path = ?path.display(),
                        "No LLVM location specified and no LLVM installation found in \
                        default path. Using system LLVM version 21. Output may be broken. \
                        {}",
                        LLVM_HINT
                    );
                    let tool_path = format!("{}-{}", tool, 21);
                    PathBuf::from(tool_path)
                }
            }
        }
    }
}

#[cfg(test)]
impl Default for LlvmLocation {
    fn default() -> Self {
        LlvmLocation::DefaultPath(PathBuf::new())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryenLocation {
    UserProvided(PathBuf),
    DefaultPath(PathBuf),
}

impl BinaryenLocation {
    pub fn get_tool_path(&self, tool: &str) -> PathBuf {
        match self {
            // Never override a user-provided path...
            Self::UserProvided(path) => path.join("bin").join(tool),

            // ... but a default path with fallbacks is generally acceptable.
            Self::DefaultPath(path) => {
                if path.join("bin").exists() {
                    path.join("bin").join(tool)
                } else {
                    // Default to running system binaryen if the custom toolchain is not
                    // installed.
                    tracing::warn!(
                        default_path = ?path.display(),
                        "No binaryen location specified and no binaryen installation found in \
                        default path. Using system binaryen. Output may be broken.\
                        {}",
                        BINARYEN_HINT
                    );
                    PathBuf::from(tool)
                }
            }
        }
    }
}

#[cfg(test)]
impl Default for BinaryenLocation {
    fn default() -> Self {
        BinaryenLocation::DefaultPath(PathBuf::new())
    }
}

/// Settings provided by user through env vars or -s flags. Some can be overridden by
/// compiler flags; e.g. `-fno-exceptions` takes priority over `-sWASM_EXCEPTIONS=1`.
#[derive(Debug)]
pub struct UserSettings {
    pub target: Target,                             // key name: TARGET
    pub target_is_set: bool,                        // whether TARGET is given
    pub sysroot_location: Option<PathBuf>,          // key name: SYSROOT
    pub sysroot_prefix: PathBuf,                    // key name: SYSROOT_PREFIX
    pub llvm_location: LlvmLocation,                // key name: LLVM_LOCATION
    pub binaryen_location: BinaryenLocation,        // key name: BINARYEN_LOCATION
    pub extra_compiler_flags: Vec<String>,          // key name: COMPILER_FLAGS
    pub extra_compiler_post_flags: Vec<String>,     // key name: COMPILER_POST_FLAGS
    pub extra_compiler_flags_c: Vec<String>,        // key name: COMPILER_FLAGS_C
    pub extra_compiler_post_flags_c: Vec<String>,   // key name: COMPILER_POST_FLAGS_C
    pub extra_compiler_flags_cxx: Vec<String>,      // key name: COMPILER_FLAGS_CXX
    pub extra_compiler_post_flags_cxx: Vec<String>, // key name: COMPILER_POST_FLAGS_CXX
    pub extra_linker_flags: Vec<String>,            // key name: LINKER_FLAGS
    pub include_cpp_symbols: bool,                  // key name: INCLUDE_CPP_SYMBOLS
    pub run_wasm_opt: Option<bool>,                 // key name: RUN_WASM_OPT
    pub wasm_opt_flags: Vec<String>,                // key name: WASM_OPT_FLAGS
    pub wasm_opt_suppress_default: bool,            // key name: WASM_OPT_SUPPRESS_DEFAULT
    pub wasm_opt_preserve_unoptimized: bool,        // key name: WASM_OPT_PRESERVE_UNOPTIMIZED
    pub module_kind: Option<ModuleKind>,            // key name: MODULE_KIND
    pub wasm_exceptions: WasmExceptionStyle,        // key name: WASM_EXCEPTIONS
    pub pic: bool,                                  // key name: PIC
    pub link_symbolic: Option<bool>,                // key name: LINK_SYMBOLIC
    pub generate_shell_script: bool,                // key name: GENERATE_SHELL_SCRIPT
    pub shell_script_wasmer_args: Vec<String>,      // key name: SHELL_SCRIPT_WASMER_ARGS
    pub discard_unsupported_flags: bool,            // key name: DISCARD_UNSUPPORTED_FLAGS
    pub autoconf_workarounds: bool,                 // key name: AUTOCONF_WORKAROUNDS
    pub pure: bool,                                 // key name: PURE
}

// For tests, most of which are about v1; those of v2 call set_target.
#[cfg(test)]
impl Default for UserSettings {
    fn default() -> Self {
        gather_user_settings(&["TARGET=wasm32-wasi".to_owned()], &Default::default()).unwrap()
    }
}

impl UserSettings {
    /// Applies a `--target`/`-target` in `args` the way the compiler does. Used in PURE mode,
    /// which passes the arguments on unchanged.
    pub fn apply_target_arg(&mut self, args: &[String]) {
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let value = match arg.as_str() {
                "--target" | "-target" => iter.next().map(String::as_str),
                _ => arg.strip_prefix("--target="),
            };
            if let Some(value) = value {
                self.select_target(value);
            }
        }
    }

    /// Applies the value of a `--target`/`-target` argument. A v2 triple selects v2. A WASI
    /// triple selects v1, so that v1 build systems keep building for it, unless the TARGET
    /// setting says otherwise.
    pub fn select_target(&mut self, triple: &str) {
        match Target::from_target_arg(triple) {
            Some(Target::Wasix) if self.target_is_set => {}
            Some(target) => self.set_target(target),
            None => {}
        }
    }

    /// Switch to `target`, e.g. when the compiler is given `--target=wasm32-wasixv2`.
    /// A default LLVM location follows the target; a user-provided one is kept.
    pub fn set_target(&mut self, target: Target) {
        self.target = target;
        if let LlvmLocation::DefaultPath(_) = self.llvm_location {
            self.llvm_location = LlvmLocation::DefaultPath(target.default_llvm_location());
        }
    }

    /// Whether this is v2's configuration for programs that fork. It has no dynamic linking.
    pub fn is_v2_asyncify(&self) -> bool {
        self.target.is_v2() && !self.wasm_exceptions.is_enabled()
    }

    /// For tools that work with the objects of both targets: if the LLVM of the target is not
    /// installed, use that of the other one.
    pub fn accept_llvm_of_other_target(&mut self) {
        if let LlvmLocation::DefaultPath(path) = &mut self.llvm_location
            && !path.join("bin").exists()
        {
            let other = match self.target {
                Target::Wasix => Target::WasixV2,
                Target::WasixV2 => Target::Wasix,
            };
            let other = path.with_file_name(other.default_llvm_dir());
            if other.join("bin").exists() {
                *path = other;
            }
        }
    }

    pub fn sysroot_location(&self) -> Result<PathBuf> {
        if let Some(sysroot) = self.sysroot_location.as_deref() {
            Ok(sysroot.to_owned())
        } else if self.target.is_v2() {
            // One sysroot per v2 build configuration: exception handling
            // (the default), a native EH/PIC archive, or asyncify without EH,
            // where PIC has no effect.
            match (self.wasm_exceptions, self.pic) {
                (WasmExceptionStyle::Off, _) => {
                    Ok(self.sysroot_prefix.join("sysroot-wasixv2-asyncify"))
                }
                (_, true) => Ok(self.sysroot_prefix.join("sysroot-wasixv2-ehpic")),
                (_, false) => Ok(self.sysroot_prefix.join("sysroot-wasixv2")),
            }
        } else {
            match (self.wasm_exceptions, self.pic) {
                (WasmExceptionStyle::Legacy, true) => Ok(self.sysroot_prefix.join("sysroot-ehpic")),
                (WasmExceptionStyle::Legacy, false) => Ok(self.sysroot_prefix.join("sysroot-eh")),
                (WasmExceptionStyle::Exnref, true) => {
                    Ok(self.sysroot_prefix.join("sysroot-exnref-ehpic"))
                }
                (WasmExceptionStyle::Exnref, false) => {
                    Ok(self.sysroot_prefix.join("sysroot-exnref-eh"))
                }
                (WasmExceptionStyle::Off, true) => {
                    bail!("PIC without wasm exceptions is not a valid build configuration")
                }
                (WasmExceptionStyle::Off, false) => Ok(self.sysroot_prefix.join("sysroot")),
            }
        }
    }

    pub fn ensure_sysroot_location(&self) -> Result<PathBuf> {
        let sysroot = self.sysroot_location()?;
        if !sysroot.is_dir() {
            if self.sysroot_location.is_some() {
                bail!("sysroot does not exist: {}", sysroot.display());
            }
            // v1 is not the default, so without the setting a `--target` chose it.
            let chosen_by = match self.target {
                Target::Wasix if !self.target_is_set => " (selected by --target)",
                _ => "",
            };
            bail!(
                "No sysroot for {}{chosen_by} found at {}. {}",
                self.target.triple(),
                sysroot.display(),
                self.target.install_hint()
            );
        }
        Ok(sysroot)
    }

    pub fn module_kind(&self) -> ModuleKind {
        match (self.module_kind, self.pic) {
            (Some(kind), _) => kind,
            (None, true) => ModuleKind::DynamicMain,
            (None, false) => ModuleKind::StaticMain,
        }
    }
}

pub fn get_args_and_user_settings() -> Result<(Vec<String>, UserSettings)> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let envs = std::env::vars().collect();
    let (settings_args, args) = separate_user_settings_from_tool_args(args);
    let user_settings = gather_user_settings(&settings_args, &envs)?;
    Ok((args, user_settings))
}

fn separate_user_settings_from_tool_args(args: Vec<String>) -> (Vec<String>, Vec<String>) {
    let mut settings_args = Vec::new();
    let mut tool_args = Vec::new();

    for arg in args {
        if arg
            .strip_prefix("-s")
            .is_some_and(|rest| rest.starts_with(char::is_uppercase))
            && arg.contains('=')
        {
            settings_args.push(arg[2..].to_owned());
        } else {
            tool_args.push(arg);
        }
    }

    (settings_args, tool_args)
}

pub fn gather_user_settings(
    args: &[String],
    envs: &HashMap<String, String>,
) -> Result<UserSettings> {
    let target_setting = try_get_user_setting_value("TARGET", args, envs)?;
    let target_is_set = target_setting.is_some();
    let target = match target_setting {
        Some(value) => Target::from_setting(&value)?,
        None => Target::default(),
    };

    let llvm_location = match try_get_user_setting_value("LLVM_LOCATION", args, envs)? {
        Some(path) => LlvmLocation::UserProvided(PathBuf::from(path)),
        None => LlvmLocation::DefaultPath(target.default_llvm_location()),
    };

    let binaryen_location = match try_get_user_setting_value("BINARYEN_LOCATION", args, envs)? {
        Some(path) => BinaryenLocation::UserProvided(PathBuf::from(path)),
        None => BinaryenLocation::DefaultPath(
            std::env::home_dir()
                .map(|home| home.join(".wasixcc/binaryen"))
                .unwrap_or_else(|| PathBuf::from("/lib/wasixcc/binaryen")),
        ),
    };

    let sysroot_location = try_get_user_setting_value("SYSROOT", args, envs)?;

    let sysroot_prefix = try_get_user_setting_value("SYSROOT_PREFIX", args, envs)?
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".wasixcc/sysroot")))
        .unwrap_or_else(|| PathBuf::from("/lib/wasixcc/sysroot"));

    let extra_compiler_flags = match try_get_user_setting_value("COMPILER_FLAGS", args, envs)? {
        Some(flags) => read_string_list_user_setting(&flags),
        None => vec![],
    };

    let extra_compiler_post_flags =
        match try_get_user_setting_value("COMPILER_POST_FLAGS", args, envs)? {
            Some(flags) => read_string_list_user_setting(&flags),
            None => vec![],
        };

    let extra_compiler_flags_c = match try_get_user_setting_value("COMPILER_FLAGS_C", args, envs)? {
        Some(flags) => read_string_list_user_setting(&flags),
        None => vec![],
    };

    let extra_compiler_post_flags_c =
        match try_get_user_setting_value("COMPILER_POST_FLAGS_C", args, envs)? {
            Some(flags) => read_string_list_user_setting(&flags),
            None => vec![],
        };

    let extra_compiler_flags_cxx =
        match try_get_user_setting_value("COMPILER_FLAGS_CXX", args, envs)? {
            Some(flags) => read_string_list_user_setting(&flags),
            None => vec![],
        };

    let extra_compiler_post_flags_cxx =
        match try_get_user_setting_value("COMPILER_POST_FLAGS_CXX", args, envs)? {
            Some(flags) => read_string_list_user_setting(&flags),
            None => vec![],
        };

    let extra_linker_flags = match try_get_user_setting_value("LINKER_FLAGS", args, envs)? {
        Some(flags) => read_string_list_user_setting(&flags),
        None => vec![],
    };

    let include_cpp_symbols = match try_get_user_setting_value("INCLUDE_CPP_SYMBOLS", args, envs)? {
        Some(value) => read_bool_user_setting(&value)
            .with_context(|| format!("Invalid value {value} for INCLUDE_CPP_SYMBOLS"))?,
        None => false,
    };

    let wasm_opt_flags = match try_get_user_setting_value("WASM_OPT_FLAGS", args, envs)? {
        Some(flags) => read_string_list_user_setting(&flags),
        None => vec![],
    };

    let run_wasm_opt = match try_get_user_setting_value("RUN_WASM_OPT", args, envs)? {
        Some(value) => Some(
            read_bool_user_setting(&value)
                .with_context(|| format!("Invalid value {value} for RUN_WASM_OPT"))?,
        ),
        None => {
            if wasm_opt_flags.is_empty() {
                None
            } else {
                // Assume user wants to run wasm-opt if flags are provided
                Some(true)
            }
        }
    };

    let wasm_opt_suppress_default =
        match try_get_user_setting_value("WASM_OPT_SUPPRESS_DEFAULT", args, envs)? {
            Some(value) => read_bool_user_setting(&value)
                .with_context(|| format!("Invalid value {value} for WASM_OPT_SUPPRESS_DEFAULT"))?,
            None => false,
        };

    let wasm_opt_preserve_unoptimized =
        match try_get_user_setting_value("WASM_OPT_PRESERVE_UNOPTIMIZED", args, envs)? {
            Some(value) => read_bool_user_setting(&value).with_context(|| {
                format!("Invalid value {value} for WASM_OPT_PRESERVE_UNOPTIMIZED")
            })?,
            None => false,
        };

    let module_kind = match try_get_user_setting_value("MODULE_KIND", args, envs)? {
        Some(kind) => Some(match kind.as_str() {
            "static-main" => ModuleKind::StaticMain,
            "dynamic-main" => ModuleKind::DynamicMain,
            "shared-library" => ModuleKind::SharedLibrary,
            "object-file" => ModuleKind::ObjectFile,
            _ => bail!("Unknown module kind: {}", kind),
        }),
        None => None, // Default to static main
    };

    let wasm_exceptions =
        match try_get_user_setting_value("WASM_EXCEPTIONS", args, envs)?.as_deref() {
            Some("legacy") => WasmExceptionStyle::Legacy,
            Some("exnref") => WasmExceptionStyle::Exnref,
            Some(value) => {
                if read_bool_user_setting(value)
                    .with_context(|| format!("Invalid value {value} for WASM_EXCEPTIONS"))?
                {
                    WasmExceptionStyle::Exnref
                } else {
                    WasmExceptionStyle::Off
                }
            }
            None => WasmExceptionStyle::Exnref,
        };

    let pic = match try_get_user_setting_value("PIC", args, envs)? {
        Some(value) => read_bool_user_setting(&value)
            .with_context(|| format!("Invalid value {value} for PIC"))?,
        None => false,
    };

    let link_symbolic = match try_get_user_setting_value("LINK_SYMBOLIC", args, envs)? {
        Some(value) => Some(
            read_bool_user_setting(&value)
                .with_context(|| format!("Invalid value {value} for LINK_SYMBOLIC"))?,
        ),
        // The default depends on the target, which arguments can still change.
        None => None,
    };

    let generate_shell_script =
        match try_get_user_setting_value("GENERATE_SHELL_SCRIPT", args, envs)? {
            Some(value) => read_bool_user_setting(&value)
                .with_context(|| format!("Invalid value {value} for GENERATE_SHELL_SCRIPT"))?,
            None => false,
        };

    let shell_script_wasmer_args =
        match try_get_user_setting_value("SHELL_SCRIPT_WASMER_ARGS", args, envs)? {
            Some(flags) => read_string_list_user_setting(&flags),
            None => vec![],
        };

    let discard_unsupported_flags =
        match try_get_user_setting_value("DISCARD_UNSUPPORTED_FLAGS", args, envs)? {
            Some(value) => read_bool_user_setting(&value)
                .with_context(|| format!("Invalid value {value} for DISCARD_UNSUPPORTED_FLAGS"))?,
            None => false,
        };

    let autoconf_workarounds = match try_get_user_setting_value("AUTOCONF_WORKAROUNDS", args, envs)?
    {
        Some(value) => read_bool_user_setting(&value)
            .with_context(|| format!("Invalid value {value} for AUTOCONF_WORKAROUNDS"))?,
        None => false,
    };

    let pure = match try_get_user_setting_value("PURE", args, envs)? {
        Some(value) => read_bool_user_setting(&value)
            .with_context(|| format!("Invalid value {value} for PURE"))?,
        None => false,
    };

    Ok(UserSettings {
        target,
        target_is_set,
        sysroot_location: sysroot_location.map(Into::into),
        sysroot_prefix,
        llvm_location,
        binaryen_location,
        extra_compiler_flags,
        extra_compiler_post_flags,
        extra_compiler_flags_c,
        extra_compiler_post_flags_c,
        extra_compiler_flags_cxx,
        extra_compiler_post_flags_cxx,
        extra_linker_flags,
        include_cpp_symbols,
        run_wasm_opt,
        wasm_opt_flags,
        wasm_opt_suppress_default,
        wasm_opt_preserve_unoptimized,
        module_kind,
        wasm_exceptions,
        pic,
        link_symbolic,
        generate_shell_script,
        shell_script_wasmer_args,
        discard_unsupported_flags,
        autoconf_workarounds,
        pure,
    })
}

fn read_string_list_user_setting(value: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut chars = value.chars();

    let mut push_current = |current: &mut String| {
        let trimmed = current.trim().to_owned();
        if !trimmed.is_empty() {
            result.push(current.trim().to_owned())
        }
        current.clear();
    };

    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(':') => current.push(':'),
                Some(ch) => {
                    current.push('\\');
                    current.push(ch);
                }
                None => current.push('\\'),
            },

            ':' => push_current(&mut current),

            ch => current.push(ch),
        }
    }

    push_current(&mut current);

    result
}

fn read_bool_user_setting(value: &str) -> Option<bool> {
    match value.to_lowercase().as_str() {
        "1" | "true" | "yes" => Some(true),
        "0" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn try_get_user_setting_value(
    name: &str,
    args: &[String],
    envs: &HashMap<String, String>,
) -> Result<Option<String>> {
    for arg in args {
        if arg.starts_with(&format!("{}=", name)) {
            let value = arg.split('=').nth(1).unwrap();
            return Ok(Some(value.to_owned()));
        }
    }

    let env_name = format!("WASIXCC_{}", name);
    if let Some(env_value) = envs.get(&env_name) {
        return Ok(Some(env_value.clone()));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::ModuleKind;
    use std::path::PathBuf;

    #[test]
    fn test_read_string_list_user_setting() {
        let value = "a:b\\:c:d";
        let list = read_string_list_user_setting(value);
        assert_eq!(list, vec!["a", "b:c", "d"]);
    }

    #[test]
    fn test_read_bool_user_setting() {
        assert_eq!(read_bool_user_setting("1"), Some(true));
        assert_eq!(read_bool_user_setting("true"), Some(true));
        assert_eq!(read_bool_user_setting("Yes"), Some(true));
        assert_eq!(read_bool_user_setting("0"), Some(false));
        assert_eq!(read_bool_user_setting("false"), Some(false));
        assert_eq!(read_bool_user_setting("No"), Some(false));
        assert_eq!(read_bool_user_setting("invalid"), None);
    }

    #[test]
    fn test_separate_user_settings_args() {
        let args = vec![
            "-sA=1".to_string(),
            "-c".to_string(),
            "-sB=2".to_string(),
            "file.c".to_string(),
        ];
        let (settings, rest) = separate_user_settings_from_tool_args(args.clone());
        assert_eq!(settings, vec!["A=1".to_string(), "B=2".to_string()]);
        assert_eq!(rest, vec!["-c".to_string(), "file.c".to_string()]);
    }

    #[test]
    fn test_separate_user_settings_args_does_not_match_compiler_flags() {
        // Flags like -std=c++20 should NOT be treated as user settings
        let args = vec![
            "-std=c++20".to_string(),
            "-sSYSROOT=/path".to_string(),
            "-std=c11".to_string(),
            "-static".to_string(),
            "-stack-size=1000".to_string(),
            "-save-temps".to_string(),
            "file.c".to_string(),
        ];
        let (settings, rest) = separate_user_settings_from_tool_args(args.clone());
        // Only -sSYSROOT should be a settings arg (starts with -s and has uppercase letter)
        assert_eq!(settings, vec!["SYSROOT=/path".to_string()]);
        // All other flags should be passed as tool args
        assert_eq!(
            rest,
            vec![
                "-std=c++20".to_string(),
                "-std=c11".to_string(),
                "-static".to_string(),
                "-stack-size=1000".to_string(),
                "-save-temps".to_string(),
                "file.c".to_string(),
            ]
        );
    }

    #[test]
    fn test_try_get_user_setting_value_arg_and_env() {
        let args = vec!["FOO=bar".to_string()];
        let envs = HashMap::new();
        let got = try_get_user_setting_value("FOO", &args, &envs).unwrap();
        assert_eq!(got, Some("bar".to_string()));
        // fallback to env
        let args2: Vec<String> = Vec::new();
        let mut envs2 = HashMap::new();
        envs2.insert("WASIXCC_FOO".to_string(), "baz".to_string());
        let got2 = try_get_user_setting_value("FOO", &args2, &envs2).unwrap();
        assert_eq!(got2, Some("baz".to_string()));
    }

    #[test]
    fn test_gather_user_settings() {
        let args = vec![
            "SYSROOT=/sys".to_string(),
            "COMPILER_FLAGS=a:b".to_string(),
            "LINKER_FLAGS=x:y".to_string(),
            "RUN_WASM_OPT=1".to_string(),
            "WASM_OPT_FLAGS=m:n".to_string(),
            "MODULE_KIND=shared-library".to_string(),
            "WASM_EXCEPTIONS=yes".to_string(),
            "PIC=false".to_string(),
        ];
        let envs = HashMap::new();
        let settings = gather_user_settings(&args, &envs).unwrap();
        assert_eq!(settings.sysroot_location, Some(PathBuf::from("/sys")));
        assert_eq!(
            settings.extra_compiler_flags,
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            settings.extra_linker_flags,
            vec!["x".to_string(), "y".to_string()]
        );
        assert_eq!(settings.run_wasm_opt, Some(true));
        assert_eq!(
            settings.wasm_opt_flags,
            vec!["m".to_string(), "n".to_string()]
        );
        assert_eq!(settings.module_kind, Some(ModuleKind::SharedLibrary));
        assert_eq!(settings.wasm_exceptions, WasmExceptionStyle::Exnref);
        assert!(!settings.pic);
        assert_eq!(settings.target, Target::WasixV2);
    }

    #[test]
    fn test_target_setting() {
        let envs = HashMap::new();
        for value in ["wasm32-wasixv2", "wasm32-unknown-wasixv2", "wasixv2", "v2"] {
            let settings = gather_user_settings(&[format!("TARGET={value}")], &envs).unwrap();
            assert_eq!(settings.target, Target::WasixV2, "TARGET={value}");
        }
        for value in ["wasm32-wasi", "wasix", "v1"] {
            let settings = gather_user_settings(&[format!("TARGET={value}")], &envs).unwrap();
            assert_eq!(settings.target, Target::Wasix, "TARGET={value}");
        }
        assert!(gather_user_settings(&["TARGET=x86_64-linux-gnu".to_string()], &envs).is_err());

        // -sTARGET beats WASIXCC_TARGET, which beats the default.
        let mut envs = HashMap::new();
        assert_eq!(
            gather_user_settings(&[], &envs).unwrap().target,
            Target::WasixV2
        );
        envs.insert("WASIXCC_TARGET".to_string(), "wasm32-wasi".to_string());
        let settings = gather_user_settings(&[], &envs).unwrap();
        assert_eq!(settings.target, Target::Wasix);
        let settings = gather_user_settings(&["TARGET=wasm32-wasixv2".to_string()], &envs).unwrap();
        assert_eq!(settings.target, Target::WasixV2);
    }

    #[test]
    fn test_pure_setting_and_target_arg() {
        let envs = HashMap::new();
        assert!(!gather_user_settings(&[], &envs).unwrap().pure);
        let mut envs = HashMap::new();
        envs.insert("WASIXCC_PURE".to_string(), "yes".to_string());
        let mut settings = gather_user_settings(&[], &envs).unwrap();
        assert!(settings.pure);
        assert!(gather_user_settings(&["PURE=maybe".to_string()], &envs).is_err());

        // The target is taken from each spelling clang accepts.
        settings.apply_target_arg(&["--target=wasm32-unknown-unknown".to_string()]);
        assert_eq!(settings.target, Target::WasixV2);
        for args in [
            vec!["--target=wasm32-wasi".to_string()],
            vec!["-target".to_string(), "wasm32-wasmer-wasi".to_string()],
            vec!["--target".to_string(), "wasm32-wasip1".to_string()],
        ] {
            let mut settings = gather_user_settings(&[], &envs).unwrap();
            settings.apply_target_arg(&args);
            assert_eq!(settings.target, Target::Wasix, "{args:?}");
            settings.apply_target_arg(&["--target=wasm32-wasixv2".to_string()]);
            assert_eq!(settings.target, Target::WasixV2);
        }
        for triple in [
            "wasm32-wasixv2",
            "wasm32-unknown-wasixv2",
            "wasm32-wasmer-wasixv2",
        ] {
            let mut settings = gather_user_settings(&["TARGET=v1".to_string()], &envs).unwrap();
            settings.apply_target_arg(&[format!("--target={triple}")]);
            assert_eq!(settings.target, Target::WasixV2, "{triple}");
        }
    }

    #[test]
    fn test_target_selects_default_locations() {
        let envs = HashMap::new();
        let v1 = gather_user_settings(
            &["SYSROOT_PREFIX=/p".to_string(), "TARGET=v1".to_string()],
            &envs,
        )
        .unwrap();
        let v2 = gather_user_settings(&["SYSROOT_PREFIX=/p".to_string()], &envs).unwrap();
        assert_eq!(
            v1.sysroot_location().unwrap(),
            PathBuf::from("/p/sysroot-exnref-eh")
        );
        assert_eq!(
            v2.sysroot_location().unwrap(),
            PathBuf::from("/p/sysroot-wasixv2")
        );
        let LlvmLocation::DefaultPath(v1_llvm) = &v1.llvm_location else {
            panic!("expected a default LLVM location")
        };
        let LlvmLocation::DefaultPath(v2_llvm) = &v2.llvm_location else {
            panic!("expected a default LLVM location")
        };
        assert!(v1_llvm.ends_with("llvm"), "{v1_llvm:?}");
        assert!(v2_llvm.ends_with("llvm-wasixv2"), "{v2_llvm:?}");

        // Switching target later (from --target) moves a default LLVM
        // location along, but never a user-provided one.
        let mut settings = gather_user_settings(&[], &envs).unwrap();
        settings.set_target(Target::Wasix);
        assert_eq!(settings.llvm_location, v1.llvm_location);
        let mut settings =
            gather_user_settings(&["LLVM_LOCATION=/my/llvm".to_string()], &envs).unwrap();
        settings.set_target(Target::Wasix);
        assert_eq!(
            settings.llvm_location,
            LlvmLocation::UserProvided(PathBuf::from("/my/llvm"))
        );
    }

    #[test]
    fn test_sysroot_setting_overrides_v2_sysroot() {
        let envs = HashMap::new();
        let settings = gather_user_settings(
            &["TARGET=v2".to_string(), "SYSROOT=/my/sysroot".to_string()],
            &envs,
        )
        .unwrap();
        assert_eq!(
            settings.sysroot_location().unwrap(),
            PathBuf::from("/my/sysroot")
        );
    }

    #[test]
    fn test_tools_accept_the_llvm_of_the_other_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (v1, v2) = (tmp.path().join("llvm"), tmp.path().join("llvm-wasixv2"));
        let accepted = |location: LlvmLocation| {
            let mut us = gather_user_settings(&[], &HashMap::new()).unwrap();
            us.llvm_location = location;
            us.accept_llvm_of_other_target();
            us.llvm_location
        };
        let default_v2 = LlvmLocation::DefaultPath(v2.clone());

        assert_eq!(accepted(default_v2.clone()), default_v2);
        std::fs::create_dir_all(v1.join("bin")).unwrap();
        assert_eq!(accepted(default_v2.clone()), LlvmLocation::DefaultPath(v1));
        // Never instead of one that the user names.
        let user = LlvmLocation::UserProvided(v2.clone());
        assert_eq!(accepted(user.clone()), user);
        std::fs::create_dir_all(v2.join("bin")).unwrap();
        assert_eq!(accepted(default_v2.clone()), default_v2);
    }
}
