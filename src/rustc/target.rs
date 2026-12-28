//! What a target looks like to the compiler, and what files a compilation
//! leaves behind.
//!
//! Everything is learnt in one compiler run, the way cargo does it: a crate
//! named `___` is "compiled" from an empty stdin with `--print=file-names`
//! for every crate type, then `--print=sysroot`, `--print=split-debuginfo`,
//! `--print=crate-name` (a separator: it prints `___` again) and
//! `--print=cfg`. Crate types the target cannot produce are named in
//! warnings on stderr, and have no line on stdout.

use std::path::{Path, PathBuf};

use super::Error;
use super::cache::{Cache, stamp};

/// The name of the crate the compiler is asked about.
const PROBE: &str = "___";

/// A kind of crate the compiler can produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CrateType {
    /// An executable.
    Bin,
    /// `lib`: the compiler's choice of library, which is an `rlib`.
    Lib,
    /// A Rust static library.
    Rlib,
    /// A Rust dynamic library.
    Dylib,
    /// A dynamic library for other languages.
    Cdylib,
    /// A static library for other languages.
    Staticlib,
    /// A procedural macro, loaded by the compiler.
    ProcMacro,
}

impl CrateType {
    /// The crate types asked about, in the order of the command line. `lib`
    /// is not among them: it is answered as `rlib`.
    pub const PROBED: [CrateType; 6] = [
        CrateType::Bin,
        CrateType::Rlib,
        CrateType::Dylib,
        CrateType::Cdylib,
        CrateType::Staticlib,
        CrateType::ProcMacro,
    ];

    /// The name as given to `--crate-type`.
    pub fn as_str(self) -> &'static str {
        match self {
            CrateType::Bin => "bin",
            CrateType::Lib => "lib",
            CrateType::Rlib => "rlib",
            CrateType::Dylib => "dylib",
            CrateType::Cdylib => "cdylib",
            CrateType::Staticlib => "staticlib",
            CrateType::ProcMacro => "proc-macro",
        }
    }

    /// The crate type of that name, as written in a manifest or on the
    /// command line.
    pub fn from_name(name: &str) -> Option<CrateType> {
        Some(match name {
            "bin" => CrateType::Bin,
            "lib" => CrateType::Lib,
            "rlib" => CrateType::Rlib,
            "dylib" => CrateType::Dylib,
            "cdylib" => CrateType::Cdylib,
            "staticlib" => CrateType::Staticlib,
            "proc-macro" => CrateType::ProcMacro,
            _ => return None,
        })
    }

    /// Whether producing it runs the linker. Only those can have debug
    /// information beside them.
    pub fn is_linked(self) -> bool {
        matches!(
            self,
            CrateType::Bin | CrateType::Dylib | CrateType::Cdylib | CrateType::ProcMacro
        )
    }

    /// Whether other Rust crates can depend on it, which is when the
    /// compiler writes an `.rmeta` for `--emit=metadata` that they can use.
    pub fn is_rust_lib(self) -> bool {
        matches!(
            self,
            CrateType::Lib | CrateType::Rlib | CrateType::Dylib | CrateType::ProcMacro
        )
    }

    fn probed(self) -> CrateType {
        match self {
            CrateType::Lib => CrateType::Rlib,
            other => other,
        }
    }
}

/// What goes around a crate's name in a file name: `lib` and `.rlib`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Affixes {
    /// What comes before the crate name.
    pub prefix: String,
    /// What comes after the crate name and the extra-filename.
    pub suffix: String,
}

/// One `--print=cfg` line: `unix`, or `target_os="linux"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cfg {
    /// The name before the `=`, or the whole line.
    pub name: String,
    /// The value, without its quotes. The compiler does not escape it.
    pub value: Option<String>,
}

impl Cfg {
    /// Reads one line as the compiler prints it.
    pub fn parse(line: &str) -> Cfg {
        if let Some((name, value)) = line.split_once('=')
            && let Some(value) = value.strip_prefix('"')
            && let Some(value) = value.strip_suffix('"')
        {
            return Cfg {
                name: name.to_string(),
                value: Some(value.to_string()),
            };
        }
        Cfg {
            name: line.to_string(),
            value: None,
        }
    }
}

/// What a file left by the compiler is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    /// The crate itself: the executable or the library.
    Primary,
    /// The `.rmeta` of a library, written by `--emit=metadata`.
    Metadata,
    /// Debug information kept beside the primary file. Only there when the
    /// build has debug information, and for `.dwp` and `.dSYM` when
    /// split-debuginfo is `packed`.
    DebugInfo,
    /// What a linker needs to link against a Windows DLL.
    ImportLib,
    /// Another file the linker writes that nothing else needs to find.
    Auxiliary,
}

/// A file a compilation leaves in its output directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputFile {
    /// The file's name, without a directory.
    pub name: String,
    /// What it is for.
    pub kind: FileKind,
}

/// What the compiler says about one target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetInfo {
    /// The target's name: the triple, or the file stem of a target
    /// specification file.
    pub triple: String,
    /// The compiler's sysroot.
    pub sysroot: PathBuf,
    /// For each of [`CrateType::PROBED`], its file name affixes, or `None`
    /// when the target cannot produce it.
    pub crate_types: Vec<(CrateType, Option<Affixes>)>,
    /// The values `-C split-debuginfo` accepts on this target.
    pub split_debuginfo: Vec<String>,
    /// The `--print=cfg` lines, as printed.
    pub cfg_lines: Vec<String>,
    /// The same, taken apart.
    pub cfg: Vec<Cfg>,
}

/// The arguments of the one compiler run that describes a target.
///
/// `target` is what `--target` takes (`None` for the host); `rustflags` are
/// the flags the target's crates will be compiled with, because flags can
/// change the answer (`--cfg`, `-C target-feature`, `-C panic`).
pub fn probe_args(target: Option<&str>, rustflags: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["-", "--crate-name", PROBE, "--print=file-names"]
        .map(String::from)
        .into();
    args.extend(rustflags.iter().cloned());
    if let Some(target) = target {
        args.push("--target".into());
        args.push(target.into());
    }
    for ty in CrateType::PROBED {
        args.push("--crate-type".into());
        args.push(ty.as_str().into());
    }
    args.extend(
        [
            "--print=sysroot",
            "--print=split-debuginfo",
            "--print=crate-name",
            "--print=cfg",
        ]
        .map(String::from),
    );
    args
}

/// The name of a `--target` value: itself, or for a path to a target
/// specification, the file's stem.
pub fn target_name(target: &str) -> &str {
    if target.ends_with(".json") {
        Path::new(target)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(target)
    } else {
        target
    }
}

impl TargetInfo {
    /// Asks `rustc` (through `cache`) about `target`, or about `host` when
    /// there is none. `host` is [`super::version::Version::host`].
    pub fn query(
        rustc: &Path,
        host: &str,
        target: Option<&str>,
        rustflags: &[String],
        cache: &mut Cache,
    ) -> Result<TargetInfo, Error> {
        let args = probe_args(target, rustflags);
        // A target specification is a file that can change under the same
        // command line.
        let also = match target {
            Some(t) if t.ends_with(".json") => {
                let (mtime, size) = stamp(Path::new(t)).unwrap_or_default();
                format!("{mtime}/{size}")
            }
            _ => String::new(),
        };
        let out = cache.run(rustc, &args, &also)?;
        let triple = target_name(target.unwrap_or(host));
        TargetInfo::parse(triple, &out.stdout, &out.stderr)
    }

    /// Reads what the compiler printed for [`probe_args`].
    pub fn parse(triple: &str, stdout: &str, stderr: &str) -> Result<TargetInfo, Error> {
        let bad = |detail: String| Error::Parse {
            what: "rustc --print=file-names",
            detail,
        };
        let mut lines = stdout.lines();
        let mut crate_types = Vec::new();
        for ty in CrateType::PROBED {
            let name = ty.as_str();
            let unsupported = stderr.contains(&format!("unsupported crate type `{name}`"))
                || stderr.contains(&format!("crate type `{name}` not supported"));
            if unsupported {
                crate_types.push((ty, None));
                continue;
            }
            let line = lines
                .next()
                .ok_or_else(|| bad(format!("no file name for crate type `{name}`")))?;
            let (prefix, suffix) = line
                .split_once(PROBE)
                .ok_or_else(|| bad(format!("file name `{line}` for crate type `{name}`")))?;
            crate_types.push((
                ty,
                Some(Affixes {
                    prefix: prefix.to_string(),
                    suffix: suffix.to_string(),
                }),
            ));
        }
        let sysroot = lines
            .next()
            .filter(|l| !l.is_empty())
            .ok_or_else(|| bad("no sysroot".into()))?;
        let mut split_debuginfo = Vec::new();
        loop {
            match lines.next() {
                Some(PROBE) => break,
                Some(line) => split_debuginfo.push(line.to_string()),
                None => return Err(bad("no crate name after the sysroot".into())),
            }
        }
        let cfg_lines: Vec<String> = lines.map(str::to_string).collect();
        let cfg = cfg_lines.iter().map(|l| Cfg::parse(l)).collect();
        Ok(TargetInfo {
            triple: triple.to_string(),
            sysroot: PathBuf::from(sysroot),
            crate_types,
            split_debuginfo,
            cfg_lines,
            cfg,
        })
    }

    /// Where the standard library for `triple` is:
    /// `<sysroot>/lib/rustlib/<triple>/lib`.
    pub fn rustlib_dir(&self, triple: &str) -> PathBuf {
        let mut dir = self.sysroot.clone();
        dir.extend(["lib", "rustlib", triple, "lib"]);
        dir
    }

    /// Where the standard library for this target is.
    pub fn target_libdir(&self) -> PathBuf {
        self.rustlib_dir(&self.triple)
    }

    /// Where the standard library for the host is, which build scripts and
    /// procedural macros link to.
    pub fn host_libdir(&self, host: &str) -> PathBuf {
        self.rustlib_dir(host)
    }

    /// Where the compiler's own dynamic libraries are, which a procedural
    /// macro needs on the library search path when it runs: `<sysroot>/bin`
    /// on a Windows host, `<sysroot>/lib` elsewhere.
    pub fn sysroot_dylib_dir(&self, host: &str) -> PathBuf {
        let dir = if host.contains("-windows-") {
            "bin"
        } else {
            "lib"
        };
        self.sysroot.join(dir)
    }

    /// Whether the plain cfg `name` is set (`unix`, `debug_assertions`).
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn has_cfg(&self, name: &str) -> bool {
        self.cfg.iter().any(|c| c.name == name && c.value.is_none())
    }

    /// The values of the cfg `name`, such as every `target_feature`.
    pub fn cfg_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.cfg
            .iter()
            .filter(move |c| c.name == name)
            .filter_map(|c| c.value.as_deref())
    }

    /// Whether the cfg `name` has the value `value`.
    pub fn cfg_is(&self, name: &str, value: &str) -> bool {
        self.cfg_values(name).any(|v| v == value)
    }

    /// The affixes of a crate type's file name, or `None` when the target
    /// cannot produce it.
    pub fn affixes(&self, ty: CrateType) -> Option<&Affixes> {
        let ty = ty.probed();
        self.crate_types
            .iter()
            .find(|(t, _)| *t == ty)
            .and_then(|(_, a)| a.as_ref())
    }

    /// Whether the target can produce this crate type.
    #[cfg_attr(not(test), allow(dead_code))] // Only the tests use it so far.
    pub fn supports(&self, ty: CrateType) -> bool {
        self.affixes(ty).is_some()
    }

    /// Whether `-C split-debuginfo=<value>` is accepted on this target.
    pub fn supports_split_debuginfo(&self, value: &str) -> bool {
        self.split_debuginfo.iter().any(|v| v == value)
    }

    /// The name of the file the compiler writes for a crate: `crate_name` as
    /// given to `--crate-name` (underscores, not dashes), `extra` as given
    /// to `-C extra-filename` (empty for none). `None` when the target
    /// cannot produce the crate type.
    ///
    /// `libfoo-0a1b.rlib`, `foo.exe`, `libfoo.so`, `foo.dll`, `foo.wasm`.
    pub fn file_name(&self, ty: CrateType, crate_name: &str, extra: &str) -> Option<String> {
        let affixes = self.affixes(ty)?;
        Some(format!(
            "{}{crate_name}{extra}{}",
            affixes.prefix, affixes.suffix
        ))
    }

    /// The debug information the linker leaves beside a crate's file, on
    /// targets that keep it apart:
    ///
    /// - `foo.pdb` on Windows-msvc and UEFI, beside `foo.exe` and `foo.dll`;
    /// - `foo.dSYM` and `libfoo.dylib.dSYM` (directories) on Apple targets;
    /// - `foo.dwp` and `libfoo.so.dwp` on the other targets that have a
    ///   `packed` split-debuginfo (Linux and other ELF targets).
    ///
    /// `None` for crate types that are not linked, on targets with neither
    /// (Windows-gnu, wasm) and when the crate type is not supported. See
    /// [`FileKind::DebugInfo`] for when the file really exists.
    pub fn debug_file_name(&self, ty: CrateType, crate_name: &str, extra: &str) -> Option<String> {
        if !ty.is_linked() {
            return None;
        }
        let file = self.file_name(ty, crate_name, extra)?;
        if self.cfg_is("target_vendor", "apple") {
            Some(format!("{file}.dSYM"))
        } else if self.cfg_is("target_env", "msvc") || self.cfg_is("target_os", "uefi") {
            Some(format!("{crate_name}{extra}.pdb"))
        } else if self.supports_split_debuginfo("packed") {
            Some(format!("{file}.dwp"))
        } else {
            None
        }
    }

    /// Every file a compilation of one crate type leaves in the output
    /// directory, the primary one first; `None` when the target cannot
    /// produce the crate type.
    ///
    /// The `.rmeta` is listed for the Rust library types and exists when
    /// `metadata` is among the `--emit` kinds. The dep-info file is not
    /// listed: there is one per compiler run, see [`dep_info_name`].
    pub fn outputs(&self, ty: CrateType, crate_name: &str, extra: &str) -> Option<Vec<OutputFile>> {
        let affixes = self.affixes(ty)?;
        let stem = format!("{crate_name}{extra}");
        let mut files = vec![OutputFile {
            name: format!("{}{stem}{}", affixes.prefix, affixes.suffix),
            kind: FileKind::Primary,
        }];
        let mut push = |name: String, kind: FileKind| files.push(OutputFile { name, kind });
        if ty.is_rust_lib() {
            push(rmeta_name(crate_name, extra), FileKind::Metadata);
        }
        if ty.is_linked() && affixes.suffix == ".dll" {
            if self.cfg_is("target_env", "msvc") {
                push(format!("{stem}.dll.lib"), FileKind::ImportLib);
                push(format!("{stem}.dll.exp"), FileKind::Auxiliary);
            } else {
                push(format!("lib{stem}.dll.a"), FileKind::ImportLib);
            }
        }
        if ty == CrateType::Bin && affixes.suffix == ".js" {
            // Emscripten: the JavaScript loads the WebAssembly beside it.
            push(format!("{stem}.wasm"), FileKind::Auxiliary);
        }
        if let Some(debug) = self.debug_file_name(ty, crate_name, extra) {
            push(debug, FileKind::DebugInfo);
        }
        Some(files)
    }
}

/// The name of a library's metadata file, the same on every target:
/// `libfoo-0a1b.rmeta`.
pub fn rmeta_name(crate_name: &str, extra: &str) -> String {
    format!("lib{crate_name}{extra}.rmeta")
}

/// The name of the dep-info file of a compiler run, the same on every
/// target and for every crate type: `foo-0a1b.d`.
pub fn dep_info_name(crate_name: &str, extra: &str) -> String {
    format!("{crate_name}{extra}.d")
}

#[cfg(test)]
mod tests {
    use super::super::testutil::{self, TempDir};
    use super::super::version::Version;
    use super::*;

    // Captured from rustc 1.101.0 on Linux with `--target`; the cfg lists
    // are shortened.

    const LINUX: &str = "___\nlib___.rlib\nlib___.so\nlib___.so\nlib___.a\nlib___.so\n\
/opt/rust/toolchains/stable-x86_64-unknown-linux-gnu\noff\npacked\nunpacked\n___\n\
debug_assertions\npanic=\"unwind\"\nproc_macro\ntarget_abi=\"\"\ntarget_arch=\"x86_64\"\n\
target_endian=\"little\"\ntarget_env=\"gnu\"\ntarget_family=\"unix\"\ntarget_feature=\"fxsr\"\n\
target_feature=\"sse\"\ntarget_feature=\"sse2\"\ntarget_has_atomic=\"64\"\n\
target_has_atomic=\"ptr\"\ntarget_os=\"linux\"\ntarget_pointer_width=\"64\"\n\
target_vendor=\"unknown\"\nunix\n";

    const MSVC: &str = "___.exe\nlib___.rlib\n___.dll\n___.dll\n___.lib\n___.dll\n\
/opt/rust/toolchains/stable-x86_64-unknown-linux-gnu\npacked\n___\n\
debug_assertions\npanic=\"unwind\"\nproc_macro\ntarget_abi=\"\"\ntarget_arch=\"x86_64\"\n\
target_endian=\"little\"\ntarget_env=\"msvc\"\ntarget_family=\"windows\"\n\
target_feature=\"cmpxchg16b\"\ntarget_feature=\"sse3\"\ntarget_os=\"windows\"\n\
target_pointer_width=\"64\"\ntarget_vendor=\"pc\"\nwindows\n";

    const WINDOWS_GNU: &str = "___.exe\nlib___.rlib\n___.dll\n___.dll\nlib___.a\n___.dll\n\
/opt/rust/toolchains/stable-x86_64-unknown-linux-gnu\noff\n___\n\
debug_assertions\npanic=\"unwind\"\nproc_macro\ntarget_abi=\"\"\ntarget_arch=\"x86_64\"\n\
target_endian=\"little\"\ntarget_env=\"gnu\"\ntarget_family=\"windows\"\ntarget_os=\"windows\"\n\
target_pointer_width=\"64\"\ntarget_vendor=\"pc\"\nwindows\n";

    const MACOS: &str = "___\nlib___.rlib\nlib___.dylib\nlib___.dylib\nlib___.a\nlib___.dylib\n\
/opt/rust/toolchains/stable-x86_64-unknown-linux-gnu\noff\npacked\nunpacked\n___\n\
debug_assertions\npanic=\"unwind\"\nproc_macro\ntarget_abi=\"\"\ntarget_arch=\"aarch64\"\n\
target_endian=\"little\"\ntarget_env=\"\"\ntarget_family=\"unix\"\ntarget_feature=\"aes\"\n\
target_feature=\"neon\"\ntarget_os=\"macos\"\ntarget_pointer_width=\"64\"\n\
target_vendor=\"apple\"\nunix\n";

    const WASM: &str = "___.wasm\nlib___.rlib\n___.wasm\nlib___.a\n\
/opt/rust/toolchains/stable-x86_64-unknown-linux-gnu\noff\n___\n\
debug_assertions\npanic=\"abort\"\nproc_macro\ntarget_abi=\"\"\ntarget_arch=\"wasm32\"\n\
target_endian=\"little\"\ntarget_env=\"\"\ntarget_family=\"wasm\"\n\
target_feature=\"bulk-memory\"\ntarget_os=\"unknown\"\ntarget_pointer_width=\"32\"\n\
target_vendor=\"unknown\"\n";
    const WASM_STDERR: &str = "warning: dropping unsupported crate type `dylib` for target \
`wasm32-unknown-unknown`\n\nwarning: dropping unsupported crate type `proc-macro` for target \
`wasm32-unknown-unknown`\n\nwarning: 2 warnings emitted\n\n";

    const MUSL: &str = "___\nlib___.rlib\nlib___.a\nlib___.so\n\
/opt/rust/toolchains/stable-x86_64-unknown-linux-gnu\noff\npacked\nunpacked\n___\n\
debug_assertions\ntarget_env=\"musl\"\ntarget_os=\"linux\"\ntarget_vendor=\"unknown\"\nunix\n";
    const MUSL_STDERR: &str = "warning: dropping unsupported crate type `dylib` for target \
`x86_64-unknown-linux-musl`\n\nwarning: dropping unsupported crate type `cdylib` for target \
`x86_64-unknown-linux-musl`\n\nwarning: 2 warnings emitted\n\n";

    fn names(info: &TargetInfo, ty: CrateType) -> Vec<(String, FileKind)> {
        info.outputs(ty, "my_crate", "-x1")
            .unwrap()
            .into_iter()
            .map(|f| (f.name, f.kind))
            .collect()
    }

    fn list(files: &[(&str, FileKind)]) -> Vec<(String, FileKind)> {
        files.iter().map(|(n, k)| (n.to_string(), *k)).collect()
    }

    use FileKind::{Auxiliary, DebugInfo, ImportLib, Metadata, Primary};

    #[test]
    fn probe_command_line() {
        assert_eq!(
            probe_args(None, &[]).join(" "),
            "- --crate-name ___ --print=file-names --crate-type bin --crate-type rlib \
             --crate-type dylib --crate-type cdylib --crate-type staticlib \
             --crate-type proc-macro --print=sysroot --print=split-debuginfo \
             --print=crate-name --print=cfg"
        );
        let flags = ["--cfg".to_string(), "foo".to_string()];
        let args = probe_args(Some("wasm32-wasip1"), &flags);
        assert_eq!(
            args[4..8],
            ["--cfg", "foo", "--target", "wasm32-wasip1"].map(String::from)
        );
    }

    #[test]
    fn target_names() {
        assert_eq!(
            target_name("x86_64-unknown-linux-gnu"),
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(target_name("specs/my-board.json"), "my-board");
        assert_eq!(target_name("my-board.json"), "my-board");
    }

    #[test]
    fn linux() {
        let info = TargetInfo::parse("x86_64-unknown-linux-gnu", LINUX, "").unwrap();
        assert_eq!(
            info.sysroot,
            Path::new("/opt/rust/toolchains/stable-x86_64-unknown-linux-gnu")
        );
        assert_eq!(info.split_debuginfo, ["off", "packed", "unpacked"]);
        assert!(info.has_cfg("unix") && info.has_cfg("debug_assertions"));
        assert!(!info.has_cfg("windows") && !info.has_cfg("target_os"));
        assert!(info.cfg_is("target_os", "linux"));
        assert!(info.cfg_is("target_abi", ""));
        assert_eq!(
            info.cfg_values("target_feature").collect::<Vec<_>>(),
            ["fxsr", "sse", "sse2"]
        );
        assert_eq!(info.cfg_lines.len(), info.cfg.len());
        assert_eq!(info.cfg_lines[1], "panic=\"unwind\"");
        assert_eq!(
            info.cfg[1],
            Cfg {
                name: "panic".into(),
                value: Some("unwind".into())
            }
        );
        assert_eq!(
            info.target_libdir(),
            info.sysroot
                .join("lib")
                .join("rustlib")
                .join("x86_64-unknown-linux-gnu")
                .join("lib")
        );
        assert_eq!(
            info.sysroot_dylib_dir("x86_64-unknown-linux-gnu"),
            info.sysroot.join("lib")
        );
        assert_eq!(
            info.sysroot_dylib_dir("x86_64-pc-windows-msvc"),
            info.sysroot.join("bin")
        );

        assert_eq!(
            names(&info, CrateType::Bin),
            list(&[("my_crate-x1", Primary), ("my_crate-x1.dwp", DebugInfo)])
        );
        let rlib = list(&[
            ("libmy_crate-x1.rlib", Primary),
            ("libmy_crate-x1.rmeta", Metadata),
        ]);
        assert_eq!(names(&info, CrateType::Rlib), rlib);
        assert_eq!(names(&info, CrateType::Lib), rlib);
        assert_eq!(
            names(&info, CrateType::Dylib),
            list(&[
                ("libmy_crate-x1.so", Primary),
                ("libmy_crate-x1.rmeta", Metadata),
                ("libmy_crate-x1.so.dwp", DebugInfo)
            ])
        );
        assert_eq!(
            names(&info, CrateType::Cdylib),
            list(&[
                ("libmy_crate-x1.so", Primary),
                ("libmy_crate-x1.so.dwp", DebugInfo)
            ])
        );
        assert_eq!(
            names(&info, CrateType::Staticlib),
            list(&[("libmy_crate-x1.a", Primary)])
        );
        assert_eq!(
            names(&info, CrateType::ProcMacro),
            list(&[
                ("libmy_crate-x1.so", Primary),
                ("libmy_crate-x1.rmeta", Metadata),
                ("libmy_crate-x1.so.dwp", DebugInfo)
            ])
        );
        assert_eq!(info.file_name(CrateType::Bin, "foo", "").unwrap(), "foo");
        assert_eq!(dep_info_name("my_crate", "-x1"), "my_crate-x1.d");
        assert_eq!(dep_info_name("foo", ""), "foo.d");
    }

    #[test]
    fn windows_msvc() {
        let info = TargetInfo::parse("x86_64-pc-windows-msvc", MSVC, "").unwrap();
        assert_eq!(info.split_debuginfo, ["packed"]);
        assert!(info.has_cfg("windows"));
        assert_eq!(
            names(&info, CrateType::Bin),
            list(&[("my_crate-x1.exe", Primary), ("my_crate-x1.pdb", DebugInfo)])
        );
        assert_eq!(
            names(&info, CrateType::Rlib),
            list(&[
                ("libmy_crate-x1.rlib", Primary),
                ("libmy_crate-x1.rmeta", Metadata)
            ])
        );
        assert_eq!(
            names(&info, CrateType::Cdylib),
            list(&[
                ("my_crate-x1.dll", Primary),
                ("my_crate-x1.dll.lib", ImportLib),
                ("my_crate-x1.dll.exp", Auxiliary),
                ("my_crate-x1.pdb", DebugInfo)
            ])
        );
        assert_eq!(
            names(&info, CrateType::Dylib),
            list(&[
                ("my_crate-x1.dll", Primary),
                ("libmy_crate-x1.rmeta", Metadata),
                ("my_crate-x1.dll.lib", ImportLib),
                ("my_crate-x1.dll.exp", Auxiliary),
                ("my_crate-x1.pdb", DebugInfo)
            ])
        );
        assert_eq!(
            names(&info, CrateType::Staticlib),
            list(&[("my_crate-x1.lib", Primary)])
        );
        assert_eq!(
            info.file_name(CrateType::ProcMacro, "pm", "").unwrap(),
            "pm.dll"
        );
        assert_eq!(
            info.target_libdir(),
            info.sysroot
                .join("lib")
                .join("rustlib")
                .join("x86_64-pc-windows-msvc")
                .join("lib")
        );
        assert_eq!(
            info.host_libdir("x86_64-unknown-linux-gnu"),
            info.rustlib_dir("x86_64-unknown-linux-gnu")
        );
    }

    #[test]
    fn windows_gnu() {
        let info = TargetInfo::parse("x86_64-pc-windows-gnu", WINDOWS_GNU, "").unwrap();
        assert_eq!(
            names(&info, CrateType::Bin),
            list(&[("my_crate-x1.exe", Primary)])
        );
        assert_eq!(
            names(&info, CrateType::Cdylib),
            list(&[
                ("my_crate-x1.dll", Primary),
                ("libmy_crate-x1.dll.a", ImportLib)
            ])
        );
        assert_eq!(
            names(&info, CrateType::Staticlib),
            list(&[("libmy_crate-x1.a", Primary)])
        );
        assert_eq!(info.debug_file_name(CrateType::Bin, "a", ""), None);
    }

    #[test]
    fn macos() {
        let info = TargetInfo::parse("aarch64-apple-darwin", MACOS, "").unwrap();
        assert_eq!(
            names(&info, CrateType::Bin),
            list(&[("my_crate-x1", Primary), ("my_crate-x1.dSYM", DebugInfo)])
        );
        assert_eq!(
            names(&info, CrateType::Cdylib),
            list(&[
                ("libmy_crate-x1.dylib", Primary),
                ("libmy_crate-x1.dylib.dSYM", DebugInfo)
            ])
        );
        assert_eq!(
            names(&info, CrateType::ProcMacro),
            list(&[
                ("libmy_crate-x1.dylib", Primary),
                ("libmy_crate-x1.rmeta", Metadata),
                ("libmy_crate-x1.dylib.dSYM", DebugInfo)
            ])
        );
        assert_eq!(
            names(&info, CrateType::Staticlib),
            list(&[("libmy_crate-x1.a", Primary)])
        );
        assert!(info.cfg_is("target_env", ""));
    }

    #[test]
    fn wasm_and_unsupported_crate_types() {
        let info = TargetInfo::parse("wasm32-unknown-unknown", WASM, WASM_STDERR).unwrap();
        assert!(!info.supports(CrateType::Dylib));
        assert!(!info.supports(CrateType::ProcMacro));
        assert_eq!(info.outputs(CrateType::Dylib, "a", ""), None);
        assert_eq!(info.file_name(CrateType::ProcMacro, "a", ""), None);
        assert_eq!(info.debug_file_name(CrateType::ProcMacro, "a", ""), None);
        assert_eq!(
            names(&info, CrateType::Bin),
            list(&[("my_crate-x1.wasm", Primary)])
        );
        assert_eq!(
            names(&info, CrateType::Cdylib),
            list(&[("my_crate-x1.wasm", Primary)])
        );
        assert_eq!(
            names(&info, CrateType::Staticlib),
            list(&[("libmy_crate-x1.a", Primary)])
        );
        assert_eq!(info.split_debuginfo, ["off"]);
        assert!(!info.has_cfg("unix"));

        let musl = TargetInfo::parse("x86_64-unknown-linux-musl", MUSL, MUSL_STDERR).unwrap();
        assert!(!musl.supports(CrateType::Dylib) && !musl.supports(CrateType::Cdylib));
        assert_eq!(
            musl.file_name(CrateType::Staticlib, "a", "").unwrap(),
            "liba.a"
        );
        assert_eq!(
            musl.file_name(CrateType::ProcMacro, "a", "").unwrap(),
            "liba.so"
        );
        assert!(musl.cfg_is("target_env", "musl"));
    }

    #[test]
    fn emscripten_and_uefi_by_rule() {
        let js =
            "___.js\nlib___.rlib\n___.wasm\nlib___.a\n/s\noff\n___\ntarget_os=\"emscripten\"\n";
        let stderr = "warning: dropping unsupported crate type `dylib` for target `t`\n\
                      warning: dropping unsupported crate type `proc-macro` for target `t`\n";
        let info = TargetInfo::parse("wasm32-unknown-emscripten", js, stderr).unwrap();
        assert_eq!(
            names(&info, CrateType::Bin),
            list(&[("my_crate-x1.js", Primary), ("my_crate-x1.wasm", Auxiliary)])
        );
        let efi = "___.efi\nlib___.rlib\n___.lib\n/s\npacked\n___\ntarget_os=\"uefi\"\n";
        let stderr = "error: crate type `dylib` not supported\n\
                      warning: dropping unsupported crate type `cdylib` for target `t`\n\
                      warning: dropping unsupported crate type `proc-macro` for target `t`\n";
        let info = TargetInfo::parse("x86_64-unknown-uefi", efi, stderr).unwrap();
        assert_eq!(
            names(&info, CrateType::Bin),
            list(&[("my_crate-x1.efi", Primary), ("my_crate-x1.pdb", DebugInfo)])
        );
    }

    #[test]
    fn cfg_values_are_not_unescaped() {
        // What `--cfg 'foo="a\"b\\c d"'` prints.
        assert_eq!(
            Cfg::parse(r#"foo="a"b\c d""#),
            Cfg {
                name: "foo".into(),
                value: Some(r#"a"b\c d"#.into())
            }
        );
        assert_eq!(
            Cfg::parse("unix"),
            Cfg {
                name: "unix".into(),
                value: None
            }
        );
        assert_eq!(Cfg::parse("a=\"\"").value.as_deref(), Some(""));
        assert_eq!(Cfg::parse("odd=1").value, None);
    }

    #[test]
    fn rejects_truncated_output() {
        assert!(TargetInfo::parse("t", "", "").is_err());
        assert!(TargetInfo::parse("t", "___\nlib___.rlib\n", "").is_err());
        assert!(TargetInfo::parse("t", "a\nb\nc\nd\ne\nf\n/s\n___\n", "").is_err());
        let no_separator = LINUX.replace("unpacked\n___\n", "unpacked\n");
        assert!(TargetInfo::parse("t", &no_separator, "").is_err());
        // The warnings of a target without dylibs, but every line present:
        // the lines no longer match the crate types.
        assert!(TargetInfo::parse("t", WASM, "").is_err());
    }

    #[test]
    fn real_host() {
        use std::env::consts;
        let rustc = testutil::rustc();
        let mut cache = Cache::disabled();
        let version = Version::query(&rustc, &mut cache).unwrap();
        let info = TargetInfo::query(&rustc, &version.host, None, &[], &mut cache).unwrap();
        assert_eq!(info.triple, version.host);
        assert!(info.sysroot.is_dir());
        assert!(info.target_libdir().is_dir());
        assert_eq!(info.target_libdir(), info.host_libdir(&version.host));
        assert!(info.sysroot_dylib_dir(&version.host).is_dir());
        assert!(info.cfg_is("target_os", consts::OS));
        assert!(info.cfg_is("target_arch", consts::ARCH));
        assert_eq!(info.has_cfg("unix"), cfg!(unix));
        assert_eq!(info.has_cfg("windows"), cfg!(windows));
        assert_eq!(
            info.file_name(CrateType::Bin, "foo", "-1").unwrap(),
            format!("foo-1{}", consts::EXE_SUFFIX)
        );
        assert_eq!(
            info.file_name(CrateType::Dylib, "foo", "").unwrap(),
            format!("{}foo{}", consts::DLL_PREFIX, consts::DLL_SUFFIX)
        );
        assert_eq!(
            info.file_name(CrateType::Lib, "foo", "").unwrap(),
            "libfoo.rlib"
        );
        assert!(info.supports(CrateType::ProcMacro));
        assert!(!info.split_debuginfo.is_empty());

        // Flags reach the compiler and show in the answer.
        let flags = ["--cfg".to_string(), "ship_probe=\"a b\"".to_string()];
        let with = TargetInfo::query(&rustc, &version.host, None, &flags, &mut cache).unwrap();
        assert!(with.cfg_is("ship_probe", "a b"));
        assert!(!info.cfg_is("ship_probe", "a b"));
    }

    /// Describing a target needs the compiler only, not the target's
    /// standard library: the embedded samples are checked against the
    /// compiler at hand.
    #[test]
    fn real_cross_targets() {
        let rustc = testutil::rustc();
        let mut cache = Cache::disabled();
        let host = Version::query(&rustc, &mut cache).unwrap().host;
        let samples = [
            ("x86_64-unknown-linux-gnu", LINUX, ""),
            ("x86_64-pc-windows-msvc", MSVC, ""),
            ("x86_64-pc-windows-gnu", WINDOWS_GNU, ""),
            ("aarch64-apple-darwin", MACOS, ""),
            ("wasm32-unknown-unknown", WASM, WASM_STDERR),
        ];
        for (triple, stdout, stderr) in samples {
            let sample = TargetInfo::parse(triple, stdout, stderr).unwrap();
            let real = TargetInfo::query(&rustc, &host, Some(triple), &[], &mut cache).unwrap();
            assert_eq!(real.triple, triple);
            assert_eq!(real.crate_types, sample.crate_types, "{triple}");
            assert_eq!(real.split_debuginfo, sample.split_debuginfo, "{triple}");
            for name in [
                "target_os",
                "target_env",
                "target_vendor",
                "target_family",
                "target_arch",
            ] {
                assert_eq!(
                    real.cfg_values(name).collect::<Vec<_>>(),
                    sample.cfg_values(name).collect::<Vec<_>>(),
                    "{triple} {name}"
                );
            }
            for ty in CrateType::PROBED {
                assert_eq!(
                    real.outputs(ty, "my_crate", "-x1"),
                    sample.outputs(ty, "my_crate", "-x1"),
                    "{triple} {}",
                    ty.as_str()
                );
            }
        }
    }

    /// Every target the compiler knows can be described. Slow: one compiler
    /// run per target.
    #[test]
    #[ignore = "runs the compiler once per built-in target"]
    fn real_every_builtin_target() {
        let rustc = testutil::rustc();
        let mut cache = Cache::disabled();
        let host = Version::query(&rustc, &mut cache).unwrap().host;
        let list = super::super::run(&rustc, &["--print=target-list".to_string()]).unwrap();
        let mut count = 0;
        for triple in list.stdout.lines() {
            let info = TargetInfo::query(&rustc, &host, Some(triple), &[], &mut cache)
                .unwrap_or_else(|e| panic!("{triple}: {e}"));
            assert!(info.supports(CrateType::Rlib), "{triple}");
            assert!(info.cfg.iter().any(|c| c.name == "target_arch"), "{triple}");
            for ty in CrateType::PROBED {
                if let Some(files) = info.outputs(ty, "a", "") {
                    assert!(files[0].name.contains('a'), "{triple}");
                }
            }
            count += 1;
        }
        assert!(count > 100, "{count} targets");
    }

    /// The names promised by [`TargetInfo::outputs`] are the files the
    /// compiler writes, for every crate type the host can link.
    #[test]
    fn real_outputs_on_host() {
        let rustc = testutil::rustc();
        let mut cache = Cache::disabled();
        let version = Version::query(&rustc, &mut cache).unwrap();
        let info = TargetInfo::query(&rustc, &version.host, None, &[], &mut cache).unwrap();
        let dir = TempDir::new("outputs");
        let lib = dir.path().join("l.rs");
        let bin = dir.path().join("b.rs");
        let pm = dir.path().join("pm.rs");
        std::fs::write(
            &lib,
            "#[unsafe(no_mangle)]\npub extern \"C\" fn ship_probe_f() {}\n",
        )
        .unwrap();
        std::fs::write(&bin, "fn main() {}\n").unwrap();
        std::fs::write(&pm, "extern crate proc_macro;\n").unwrap();
        let packed = info.supports_split_debuginfo("packed");
        for ty in CrateType::PROBED {
            let src = match ty {
                CrateType::Bin => &bin,
                CrateType::ProcMacro => &pm,
                _ => &lib,
            };
            let out = dir.path().join(ty.as_str());
            std::fs::create_dir(&out).unwrap();
            let mut cmd = std::process::Command::new(&rustc);
            cmd.arg(src)
                .args(["--crate-name", "my_crate", "--crate-type", ty.as_str()])
                .args(["-C", "extra-filename=-x1", "-g"])
                .arg("--emit=dep-info,metadata,link")
                .arg("--out-dir")
                .arg(&out);
            if packed {
                cmd.args(["-C", "split-debuginfo=packed"]);
            }
            let done = cmd.output().unwrap();
            assert!(
                done.status.success(),
                "{}: {}",
                ty.as_str(),
                String::from_utf8_lossy(&done.stderr)
            );
            let found: Vec<String> = std::fs::read_dir(&out)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            // Every file is one that was promised (`--emit=metadata` writes
            // an .rmeta for every crate type) ...
            let outputs = info.outputs(ty, "my_crate", "-x1").unwrap();
            let mut known: Vec<&str> = outputs.iter().map(|f| f.name.as_str()).collect();
            let (dep_info, rmeta) = (
                dep_info_name("my_crate", "-x1"),
                rmeta_name("my_crate", "-x1"),
            );
            known.extend([dep_info.as_str(), rmeta.as_str()]);
            for file in &found {
                assert!(
                    known.contains(&file.as_str()),
                    "{}: stray {file}",
                    ty.as_str()
                );
            }
            // ... and what must be there is. The linker's side files for a
            // DLL depend on the linker and on there being exports.
            assert!(
                found.contains(&dep_info) && found.contains(&rmeta),
                "{found:?}"
            );
            for file in &outputs {
                if !matches!(file.kind, ImportLib | Auxiliary) {
                    assert!(
                        found.contains(&file.name),
                        "{}: no {}",
                        ty.as_str(),
                        file.name
                    );
                }
            }
        }
    }
}
