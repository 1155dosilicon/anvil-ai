//! CMake configure decisions for `cc_build`: when configure can be skipped, seeded warning and
//! sanitizer flags, and the `-static` linker flag.

use std::path::Path;

use super::cc_build::{CcBuildRequest, DEFAULT_CC_FLAGS};
use super::cc_files::has_sanitizer_flag;

pub(super) const STATIC_SKIPPED_SANITIZERS: &str =
    "static_link=true skipped because sanitizers require the dynamic runtime DLLs";

/// `true` for CMake values that enable an option.
fn cmake_value_enabled(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_uppercase().as_str(),
        "" | "OFF" | "0" | "FALSE" | "NO" | "N" | "IGNORE" | "NOTFOUND"
    )
}

/// Split `-DNAME[:TYPE]=VALUE` into `(NAME, VALUE)`.
fn cmake_define(arg: &str) -> Option<(&str, &str)> {
    let (name, value) = arg.strip_prefix("-D")?.split_once('=')?;
    Some((name.split(':').next().unwrap_or(name), value))
}

/// Sanitizers or shared libraries make a static C++ runtime unsafe for CMake builds:
/// `-fsanitize=...` flags, `-D<...SANITIZ...>=<enabled>` project options, `BUILD_SHARED_LIBS=ON`.
fn cmake_static_incompatible(extra_args: &[String]) -> bool {
    has_sanitizer_flag(extra_args)
        || extra_args.iter().filter_map(|a| cmake_define(a)).any(|(name, value)| {
            let name = name.to_ascii_uppercase();
            (name.contains("SANITIZ") || name == "BUILD_SHARED_LIBS") && cmake_value_enabled(value)
        })
}

/// Read `NAME:TYPE=VALUE` from `<build>/CMakeCache.txt`.
pub(super) fn read_cmake_cache_value(build_dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(build_dir.join("CMakeCache.txt")).ok()?;
    text.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.split(':').next() == Some(name)).then(|| value.to_string())
    })
}

fn norm_path_key(p: &Path) -> String {
    let s = p.display().to_string().replace('/', "\\").to_ascii_lowercase();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
    s.trim_end_matches('\\').to_string()
}

fn has_static_flag(flags: Option<&str>) -> bool {
    flags.is_some_and(|f| f.split_whitespace().any(|t| t == "-static"))
}

/// Skip `cmake -S ... -B ...` when the Ninja build directory already exists and matches
/// the requested source dir, build type, `sanitizers`, and `static_link` mode (Ninja itself triggers a
/// reconfigure when `CMakeLists.txt` changes).
pub(super) fn can_skip_cmake_configure(
    build_path: &Path,
    req: &CcBuildRequest,
    sanitizers: &[String],
    cached_linker_flags: Option<&str>,
) -> bool {
    if req.reconfigure || !req.extra_args.is_empty() {
        return false;
    }
    if !build_path.join("build.ninja").is_file() || !build_path.join("CMakeCache.txt").is_file() {
        return false;
    }
    if read_cmake_cache_value(build_path, "CMAKE_GENERATOR").as_deref() != Some("Ninja") {
        return false;
    }
    if read_cmake_cache_value(build_path, "CMAKE_BUILD_TYPE").as_deref() != Some(req.build_type.as_str()) {
        return false;
    }
    let Some(home) = read_cmake_cache_value(build_path, "CMAKE_HOME_DIRECTORY") else {
        return false;
    };
    let ws_match = norm_path_key(Path::new(&home)) == norm_path_key(&req.workspace)
        || std::fs::canonicalize(&home)
            .ok()
            .zip(std::fs::canonicalize(&req.workspace).ok())
            .is_some_and(|(a, b)| norm_path_key(&a) == norm_path_key(&b));
    if !ws_match {
        return false;
    }
    let cached_c = read_cmake_cache_value(build_path, "CMAKE_C_FLAGS").unwrap_or_default();
    let cached_cxx = read_cmake_cache_value(build_path, "CMAKE_CXX_FLAGS").unwrap_or_default();
    if !sanitizers.is_empty() {
        let needle = format!("-fsanitize={}", sanitizers.join(","));
        let has_exact = |s: &str| s.split_whitespace().any(|tok| tok == needle);
        if !has_exact(&cached_c) && !has_exact(&cached_cxx) {
            return false;
        }
    } else if cached_c.contains("-fsanitize=")
        || cached_cxx.contains("-fsanitize=")
        || cached_linker_flags.is_some_and(|f| f.contains("-fsanitize="))
    {
        return false;
    }
    match req.static_link {
        Some(true) if !has_static_flag(cached_linker_flags) => return false,
        Some(false) if has_static_flag(cached_linker_flags) => return false,
        _ => {}
    }
    for key in ["CMAKE_C_COMPILER", "CMAKE_CXX_COMPILER"] {
        if let Some(compiler) = read_cmake_cache_value(build_path, key).filter(|v| !v.is_empty()) {
            if !Path::new(&compiler).is_file() {
                return false;
            }
        }
    }
    true
}

/// `-DCMAKE_<LANG>_FLAGS_INIT=-Wall -Wextra -fdiagnostics-parseable-fixits`: like
/// `CMAKE_EXE_LINKER_FLAGS_INIT`, only seeds a *fresh* build directory, so the build,
/// `compile_commands.json` and clangd all report the usual warnings. When `sanitizers`
/// is non-empty, passes `-fsanitize=... -fno-omit-frame-pointer` explicitly on both
/// compiler and linker flags; when switching off sanitizers in a cached sanitizer build
/// dir (`had_cached_sanitizer`), actively clears those cached flags. Seeding is skipped
/// when the caller sets any C/C++ flags variable itself; the explicit sanitizer/clear
/// flags only yield to the exact `CMAKE_<LANG>_FLAGS` the caller sets (a warning is
/// added when that drops the sanitizer instrumentation).
pub(super) fn cmake_flag_init_args(
    extra_args: &[String],
    sanitizers: &[String],
    had_cached_sanitizer: bool,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let defines: Vec<(String, &str)> = extra_args
        .iter()
        .filter_map(|a| cmake_define(a))
        .map(|(name, value)| (name.to_ascii_uppercase(), value))
        .collect();
    let user_flags = defines
        .iter()
        .any(|(n, _)| n.starts_with("CMAKE_C_FLAGS") || n.starts_with("CMAKE_CXX_FLAGS"));
    // Last `-D` wins in CMake, and `extra_args` are appended after these arguments.
    let user_lang_flags = |var: &str| defines.iter().rev().find(|(n, _)| n == var).map(|(_, v)| *v);
    if !sanitizers.is_empty() {
        let san = format!("-fsanitize={}", sanitizers.join(","));
        let flags = format!("{} {san} -fno-omit-frame-pointer", DEFAULT_CC_FLAGS.join(" "));
        let mut out = Vec::new();
        for var in ["CMAKE_C_FLAGS", "CMAKE_CXX_FLAGS"] {
            match user_lang_flags(var) {
                None => out.push(format!("-D{var}={flags}")),
                Some(v) if !v.contains("-fsanitize=") => warnings.push(format!(
                    "extra_args sets {var} without `{san}`: that code is not instrumented; add `{san} -fno-omit-frame-pointer` to it"
                )),
                Some(_) => {}
            }
        }
        if !extra_args.iter().any(|a| a.contains("CMAKE_EXE_LINKER_FLAGS")) {
            out.push(format!("-DCMAKE_EXE_LINKER_FLAGS={san}"));
        }
        if !extra_args.iter().any(|a| a.contains("CMAKE_SHARED_LINKER_FLAGS")) {
            out.push(format!("-DCMAKE_SHARED_LINKER_FLAGS={san}"));
        }
        return out;
    }
    if had_cached_sanitizer {
        let mut out = Vec::new();
        let flags = DEFAULT_CC_FLAGS.join(" ");
        for var in ["CMAKE_C_FLAGS", "CMAKE_CXX_FLAGS"] {
            if user_lang_flags(var).is_none() {
                out.push(format!("-D{var}={flags}"));
            }
        }
        if !extra_args.iter().any(|a| a.contains("CMAKE_SHARED_LINKER_FLAGS")) {
            out.push("-DCMAKE_SHARED_LINKER_FLAGS=".into());
        }
        return out;
    }
    if user_flags {
        return Vec::new();
    }
    let flags = DEFAULT_CC_FLAGS.join(" ");
    vec![
        format!("-DCMAKE_C_FLAGS_INIT={flags}"),
        format!("-DCMAKE_CXX_FLAGS_INIT={flags}"),
    ]
}

/// CMake configure arguments implementing `static_link` (standalone `.exe` without
/// `libc++.dll`/`libunwind.dll`):
///
/// * user-provided `CMAKE_EXE_LINKER_FLAGS` always wins (nothing added);
/// * `None` (default): `-DCMAKE_EXE_LINKER_FLAGS_INIT=-static`, which only seeds a
///   fresh build directory and never overrides flags cached by an earlier configure
///   (unless replacing a cached `-fsanitize=` left by an earlier sanitizer run);
/// * `Some(true)`: forces `-DCMAKE_EXE_LINKER_FLAGS=-static`;
/// * sanitizers / shared libs / `Some(false)`: no `-static`, and a cached `-static`
///   or `-fsanitize=` left by Anvil is reset.
pub(super) fn cmake_static_args(
    explicit: Option<bool>,
    has_sanitizers: bool,
    extra_args: &[String],
    cached_linker_flags: Option<&str>,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    if extra_args.iter().any(|a| a.contains("CMAKE_EXE_LINKER_FLAGS")) {
        return Vec::new();
    }
    let cached_trimmed = cached_linker_flags.map(str::trim);
    let cached_is_anvil_sanitizer = cached_trimmed.is_some_and(|f| f.starts_with("-fsanitize="));
    let reset = if (cached_trimmed == Some("-static") || cached_is_anvil_sanitizer) && !has_sanitizers {
        vec!["-DCMAKE_EXE_LINKER_FLAGS=".to_string()]
    } else {
        Vec::new()
    };
    if explicit == Some(false) {
        return reset;
    }
    if has_sanitizers || cmake_static_incompatible(extra_args) {
        if explicit == Some(true) {
            warnings.push(STATIC_SKIPPED_SANITIZERS.into());
        }
        return reset;
    }
    if explicit == Some(true) || cached_is_anvil_sanitizer {
        vec!["-DCMAKE_EXE_LINKER_FLAGS=-static".into()]
    } else {
        vec!["-DCMAKE_EXE_LINKER_FLAGS_INIT=-static".into()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::time::Duration;

    #[test]
    fn cmake_static_link_defaults_safely() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let run = |explicit, args: &[&str], cached: Option<&str>| {
            let mut w = Vec::new();
            let out = cmake_static_args(explicit, false, &s(args), cached, &mut w);
            (out, w)
        };
        // Default: only seeds a fresh build dir.
        assert_eq!(run(None, &[], None).0, s(&["-DCMAKE_EXE_LINKER_FLAGS_INIT=-static"]));
        assert_eq!(run(Some(true), &[], None).0, s(&["-DCMAKE_EXE_LINKER_FLAGS=-static"]));
        assert!(run(Some(false), &[], None).0.is_empty());
        // Sanitizers (flags or project options) and shared libs disable it.
        for args in [
            &["-DCMAKE_CXX_FLAGS=-fsanitize=address"][..],
            &["-DENABLE_SANITIZERS=ON"],
            &["-DUSE_SANITIZER:STRING=address"],
            &["-DBUILD_SHARED_LIBS=ON"],
        ] {
            assert!(run(None, args, None).0.is_empty(), "{args:?}");
        }
        assert_eq!(run(None, &["-DENABLE_SANITIZERS=OFF"], None).0.len(), 1);
        let (out, w) = run(Some(true), &["-DENABLE_SANITIZERS=ON"], None);
        assert!(out.is_empty() && w.len() == 1);
        // A cached `-static` from Anvil is reset when it no longer applies.
        assert_eq!(
            run(Some(false), &[], Some("-static")).0,
            s(&["-DCMAKE_EXE_LINKER_FLAGS="])
        );
        assert_eq!(
            run(None, &["-DENABLE_SANITIZERS=ON"], Some("-static")).0,
            s(&["-DCMAKE_EXE_LINKER_FLAGS="])
        );
        assert!(
            run(Some(false), &[], Some("-Wl,--foo")).0.is_empty(),
            "user flags untouched"
        );
        // User-provided linker flags always win.
        assert!(run(Some(true), &["-DCMAKE_EXE_LINKER_FLAGS=-s"], None).0.is_empty());
    }

    #[test]
    fn cmake_seeds_warning_flags_unless_user_sets_flags() {
        let s = |xs: &[&str]| xs.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let mut w = Vec::new();
        let seeded = cmake_flag_init_args(&[], &[], false, &mut w);
        assert_eq!(seeded.len(), 2);
        assert!(
            seeded[1].starts_with("-DCMAKE_CXX_FLAGS_INIT=-Wall -Wextra"),
            "{seeded:?}"
        );
        assert!(cmake_flag_init_args(&s(&["-DCMAKE_CXX_FLAGS=-O2"]), &[], false, &mut w).is_empty());
        assert!(cmake_flag_init_args(&s(&["-DCMAKE_C_FLAGS_DEBUG:STRING=-g3"]), &[], false, &mut w).is_empty());
        assert_eq!(
            cmake_flag_init_args(&s(&["-DBUILD_TESTING=ON"]), &[], false, &mut w).len(),
            2
        );
        let san_flags = cmake_flag_init_args(&[], &s(&["address", "undefined"]), false, &mut w);
        assert!(san_flags.iter().any(|a| a.contains("-fsanitize=address,undefined")));
        assert!(san_flags
            .iter()
            .any(|a| a == "-DCMAKE_EXE_LINKER_FLAGS=-fsanitize=address,undefined"));
        assert!(w.is_empty(), "{w:?}");
        // Per-config flags (`CMAKE_CXX_FLAGS_DEBUG`) must not drop the sanitizer instrumentation.
        let san_debug = cmake_flag_init_args(&s(&["-DCMAKE_CXX_FLAGS_DEBUG=-g3"]), &s(&["address"]), false, &mut w);
        assert!(san_debug
            .iter()
            .any(|a| a.starts_with("-DCMAKE_C_FLAGS=") && a.contains("-fsanitize=address")));
        assert!(san_debug
            .iter()
            .any(|a| a.starts_with("-DCMAKE_CXX_FLAGS=") && a.contains("-fsanitize=address")));
        assert!(w.is_empty(), "{w:?}");
        // An explicit `CMAKE_CXX_FLAGS` without `-fsanitize=` wins, but is reported.
        let san_user = cmake_flag_init_args(&s(&["-DCMAKE_CXX_FLAGS=-O2"]), &s(&["address"]), false, &mut w);
        assert!(san_user.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS=")));
        assert!(!san_user.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS=")));
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("CMAKE_CXX_FLAGS"), "{w:?}");
        w.clear();
        // Clearing cached sanitizers resets C/CXX/SHARED flags explicitly (not just `_INIT`).
        let cleared = cmake_flag_init_args(&[], &[], true, &mut w);
        assert!(cleared.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS=-Wall")));
        assert!(cleared.iter().any(|a| a.starts_with("-DCMAKE_CXX_FLAGS=-Wall")));
        assert!(cleared.iter().any(|a| a == "-DCMAKE_SHARED_LINKER_FLAGS="));
        let cleared_debug = cmake_flag_init_args(&s(&["-DCMAKE_C_FLAGS_DEBUG=-g3"]), &[], true, &mut w);
        assert!(cleared_debug.iter().any(|a| a.starts_with("-DCMAKE_C_FLAGS=-Wall")));
        // And `cmake_static_args` replaces a cached `-fsanitize=` linker flag when switching off sanitizers.
        assert_eq!(
            cmake_static_args(None, false, &[], Some("-fsanitize=address"), &mut w),
            s(&["-DCMAKE_EXE_LINKER_FLAGS=-static"])
        );
        assert_eq!(
            cmake_static_args(Some(false), false, &[], Some("-fsanitize=address"), &mut w),
            s(&["-DCMAKE_EXE_LINKER_FLAGS="])
        );
    }

    #[test]
    fn cmake_configure_skip_respects_cache_and_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("proj");
        let build = ws.join("build");
        let fake_cc = tmp.path().join("clang.exe");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(&fake_cc, b"x").unwrap();
        std::fs::write(build.join("build.ninja"), "# ninja\n").unwrap();
        let home_cmake = ws.display().to_string().replace('\\', "/");
        let cc_cmake = fake_cc.display().to_string().replace('\\', "/");
        std::fs::write(
            build.join("CMakeCache.txt"),
            format!(
                "CMAKE_GENERATOR:INTERNAL=Ninja\n\
                 CMAKE_BUILD_TYPE:STRING=Debug\n\
                 CMAKE_HOME_DIRECTORY:INTERNAL={home_cmake}\n\
                 CMAKE_CXX_COMPILER:FILEPATH={cc_cmake}\n\
                 CMAKE_EXE_LINKER_FLAGS:STRING=-static\n"
            ),
        )
        .unwrap();

        let base = || CcBuildRequest {
            workspace: ws.clone(),
            files: Vec::new(),
            output: None,
            build_dir: "build".into(),
            build_dir_explicit: false,
            build_type: "Debug".into(),
            target: None,
            sanitizers: Vec::new(),
            static_link: None,
            reconfigure: false,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(10),
        };
        let cached = read_cmake_cache_value(&build, "CMAKE_EXE_LINKER_FLAGS");
        assert!(can_skip_cmake_configure(&build, &base(), &[], cached.as_deref()));
        assert!(can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                static_link: Some(true),
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                static_link: Some(false),
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                build_type: "Release".into(),
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                reconfigure: true,
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &CcBuildRequest {
                extra_args: vec!["-DFOO=ON".into()],
                ..base()
            },
            &[],
            cached.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &base(),
            &["address".to_string()],
            cached.as_deref()
        ));

        // Exact sanitizer token matching: cached `-fsanitize=address,undefined` must NOT match `["address"]`.
        std::fs::write(
            build.join("CMakeCache.txt"),
            format!(
                "CMAKE_GENERATOR:INTERNAL=Ninja\n\
                 CMAKE_BUILD_TYPE:STRING=Debug\n\
                 CMAKE_HOME_DIRECTORY:INTERNAL={home_cmake}\n\
                 CMAKE_CXX_COMPILER:FILEPATH={cc_cmake}\n\
                 CMAKE_CXX_FLAGS:STRING=-Wall -fsanitize=address,undefined -fno-omit-frame-pointer\n\
                 CMAKE_EXE_LINKER_FLAGS:STRING=-fsanitize=address,undefined\n"
            ),
        )
        .unwrap();
        let cached_san = read_cmake_cache_value(&build, "CMAKE_EXE_LINKER_FLAGS");
        assert!(can_skip_cmake_configure(
            &build,
            &base(),
            &["address".to_string(), "undefined".to_string()],
            cached_san.as_deref()
        ));
        assert!(!can_skip_cmake_configure(
            &build,
            &base(),
            &["address".to_string()],
            cached_san.as_deref()
        ));
        assert!(!can_skip_cmake_configure(&build, &base(), &[], cached_san.as_deref()));
    }
}
