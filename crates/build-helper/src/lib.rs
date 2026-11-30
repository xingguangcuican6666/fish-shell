use std::{borrow::Cow, env, path::Path};

#[cfg(unix)]
use std::os::unix::ffi::OsStrExt as _;

pub fn env_var(name: &str) -> Option<String> {
    let err = match env::var(name) {
        Ok(p) => return Some(p),
        Err(err) => err,
    };
    use env::VarError::*;
    match err {
        NotPresent => None,
        NotUnicode(os_string) => {
            #[cfg(unix)]
            let debug = os_string.as_bytes();
            #[cfg(windows)]
            let debug = os_string.to_string_lossy();
            panic!(
                "Environment variable {name} is not valid Unicode: {:?}",
                debug
            )
        }
    }
}

pub fn workspace_root() -> &'static Path {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest_dir.ancestors().nth(2).unwrap()
}

/// Read the `version` of the main fish package out of the workspace `Cargo.toml`.
///
/// Windows cannot run `build_tools/git_version_gen.sh` (there is no `sh`), so that is the
/// fallback when no released tag is available there.
pub fn cargo_package_version() -> Option<String> {
    let manifest = std::fs::read_to_string(workspace_root().join("Cargo.toml")).ok()?;
    manifest
        .lines()
        .filter_map(|line| line.strip_prefix("version = \""))
        .filter_map(|rest| rest.split('"').next())
        .next()
        .map(str::to_owned)
}

fn cargo_target_dir() -> Cow<'static, Path> {
    option_env!("CARGO_TARGET_DIR")
        .map(|d| Cow::Borrowed(Path::new(d)))
        .unwrap_or(Cow::Owned(workspace_root().join("target")))
}

/// Like [`cargo_target_dir`], but this is the directory the *current build script* is writing
/// into (cargo sets `OUT_DIR`).
///
/// `rsconf` bakes `FISH_RESOLVED_BUILD_DIR` into the environment as the canonicalized cargo
/// target directory, which on Windows comes back with a `\\?\` verbatim prefix. `rust-embed`
/// cannot open such a path, so anything a build script hands to a proc macro must go through
/// here instead.
fn build_target_dir() -> Cow<'static, Path> {
    option_env!("OUT_DIR")
        .and_then(|out_dir| {
            // <target dir>/<profile>/build/<crate>-<hash>/out
            Path::new(out_dir).ancestors().nth(3).map(Path::to_path_buf)
        })
        .map(Cow::Owned)
        .unwrap_or_else(cargo_target_dir)
}

pub fn fish_build_dir() -> Cow<'static, Path> {
    option_env!("FISH_CMAKE_BINARY_DIR")
        .map(|d| Cow::Borrowed(Path::new(d)))
        .unwrap_or_else(cargo_target_dir)
}

pub fn fish_doc_dir() -> Cow<'static, Path> {
    build_target_dir().join("fish-docs").into()
}

fn l10n_dir() -> Cow<'static, Path> {
    workspace_root().join("localization").into()
}

pub fn ftl_dir() -> Cow<'static, Path> {
    l10n_dir().join("fluent").into()
}

pub static DEFAULT_LANGUAGE: &str = "en";

pub fn default_ftl_file() -> Cow<'static, Path> {
    ftl_dir().join(format!("{DEFAULT_LANGUAGE}.ftl")).into()
}

pub fn po_dir() -> Cow<'static, Path> {
    l10n_dir().join("po").into()
}

// TODO Move this to rsconf
pub fn rebuild_if_path_changed<P: AsRef<Path>>(path: P) {
    rsconf::rebuild_if_path_changed(path.as_ref().to_str().unwrap());
}

// TODO Move this to rsconf
pub fn rebuild_if_paths_changed<P: AsRef<Path>, I: IntoIterator<Item = P>>(paths: I) {
    for path in paths {
        rsconf::rebuild_if_path_changed(path.as_ref().to_str().unwrap());
    }
}

pub fn rebuild_if_embedded_path_changed<P: AsRef<Path>>(path: P) {
    // Not necessary in debug builds, where rust-embed reads from the filesystem.
    if cfg!(any(not(debug_assertions), windows)) {
        rebuild_if_path_changed(path);
    }
}

// Target OS for compiling our crates, as opposed to the build script.
pub fn target_os() -> String {
    env_var("CARGO_CFG_TARGET_OS").unwrap()
}

pub fn target_os_is_apple() -> bool {
    matches!(target_os().as_str(), "ios" | "macos")
}

/// Detect if we're being compiled for a BSD-derived OS, allowing targeting code conditionally with
/// `#[cfg(bsd)]`.
///
/// Rust offers fine-grained conditional compilation per-os for the popular operating systems, but
/// doesn't necessarily include less-popular forks nor does it group them into families more
/// specific than "windows" vs "unix" so we can conditionally compile code for BSD systems.
pub fn target_os_is_bsd() -> bool {
    let target_os = target_os();
    let is_bsd = target_os.ends_with("bsd") || target_os == "dragonfly";
    if matches!(
        target_os.as_str(),
        "dragonfly" | "freebsd" | "netbsd" | "openbsd"
    ) {
        assert!(is_bsd, "Target incorrectly detected as not BSD!");
    }
    is_bsd
}

pub fn target_os_is_cygwin() -> bool {
    target_os() == "cygwin"
}

#[macro_export]
macro_rules! as_os_strs {
    [ $( $x:expr ),* $(,)? ] => {
        {
            use std::ffi::OsStr;
            fn as_os_str<S: AsRef<OsStr> + ?Sized>(s: &S) -> &OsStr {
                s.as_ref()
            }
            [
                $( as_os_str($x) ),*
            ]
        }
    }
}
