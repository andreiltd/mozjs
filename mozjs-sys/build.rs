/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use bindgen::callbacks::ParseCallbacks;
use bindgen::{CodegenConfig, RustTarget};
use std::ffi::{OsStr, OsString};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};
use walkdir::WalkDir;

const ENV_VARS: &'static [&'static str] = &[
    "AR",
    "AS",
    "CC",
    "CFLAGS",
    "CLANGFLAGS",
    "CPP",
    "CPPFLAGS",
    "CXX",
    "CXXFLAGS",
    "MAKE",
    "MOZBUILD_STATE_PATH",
    "MOZTOOLS_PATH",
    "MOZJS_ARCHIVE",
    "MOZJS_CREATE_ARCHIVE",
    "MOZJS_FORCE_RERUN",
    "MOZJS_FROM_SOURCE",
    "MOZJS_REPO",
    "PYTHON",
    "STLPORT_LIBS",
];

// For `cc-rs`, `TARGET_XX` variables override non prefixed variables,
// so we should mimic this behavior when building spidermonkey to have a consistent experience.
const SM_TARGET_ENV_VARS: &'static [&'static str] = &[
    "AR",
    "AS",
    "CC",
    "CFLAGS",
    "CLANGFLAGS",
    "CPP",
    "CPPFLAGS",
    "CXX",
    "CXXFLAGS",
    "READELF",
    "OBJCOPY",
    "WASI_SDK_PATH",
];

const EXTRA_FILES: &'static [&'static str] = &["makefile.cargo"];

/// The version of moztools we expect.
#[cfg(windows)]
const MOZTOOLS_VERSION: &str = "4.0";

fn main() {
    // https://github.com/servo/mozjs/issues/113
    env::set_var("MOZCONFIG", "");

    // https://github.com/servo/servo/issues/14759
    env::set_var("MOZ_NO_DEBUG_RTL", "1");

    if let Some(path) = wasi_sdk() {
        env::set_var(
            "WASI_SYSROOT",
            PathBuf::from(&path).join("share").join("wasi-sysroot"),
        );
        env::set_var("TARGET_CC", PathBuf::from(&path).join("bin").join("clang"));
        env::set_var(
            "TARGET_CXX",
            PathBuf::from(&path).join("bin").join("clang++"),
        );
        // Use the WASI SDK's libclang for bindgen (runtime-loaded via clang-sys).
        // The SDK's C++ headers require clang 19+ builtins; system clang is often older.
        env::set_var("LIBCLANG_PATH", PathBuf::from(&path).join("lib"));
    }

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let build_dir = out_dir.join("build");

    // Check if we can link with pre-built archive, and decide if it needs to build from source.
    let mut build_from_source = should_build_from_source();
    // When using a pre-built archive, this is set to the stable cache directory
    // where the archive was extracted, so that link/include directives point
    // there directly without any copying.
    let mut lib_dir = build_dir.clone();
    if !build_from_source {
        if let Ok(archive) = env::var("MOZJS_ARCHIVE") {
            let archive_is_debug = archive.contains("-debugmozjs");
            let feature_is_debug = env::var_os("CARGO_FEATURE_DEBUGMOZJS").is_some();
            if archive_is_debug != feature_is_debug {
                panic!(
                    "MOZJS_ARCHIVE debug/release mismatch: archive `{archive}` is a {} build, \
                     but the `debugmozjs` feature is {}. The archive's prebuilt bindings must \
                     match the feature. Use a {}archive, or {} the `debugmozjs` feature.",
                    if archive_is_debug { "debug" } else { "release" },
                    if feature_is_debug {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    if feature_is_debug {
                        "-debugmozjs "
                    } else {
                        "release (no -debugmozjs) "
                    },
                    if archive_is_debug {
                        "enable"
                    } else {
                        "disable"
                    },
                );
            }
            let archive = if archive.starts_with("http://") || archive.starts_with("https://") {
                archive::download_url(&archive).expect("Failed to download MOZJS_ARCHIVE URL")
            } else {
                eprintln!("Using local prebuilt mozjs static library from {archive}");
                PathBuf::from(&archive)
            };
            // Panic directly since the archive is specified manually.
            lib_dir = archive::decompress_static_lib(&archive).unwrap();
        } else {
            let result = archive::download_archive(None)
                .and_then(|archive| archive::decompress_static_lib(&archive));
            match result {
                Ok(dir) => lib_dir = dir,
                Err(e) => {
                    println!("cargo:warning=Failed to link pre-built archive by {e}. Building from source instead.");
                    build_from_source = true;
                }
            }
        }

        if !build_from_source {
            link_static_lib_binaries(&lib_dir);
            link_bindgen_static_lib_binaries(&lib_dir);

            // The Rust source files use `include!(concat!(env!("OUT_DIR"), "/build/..."))`,
            // so the generated binding files must be present at `$OUT_DIR/build/`
            // even when the archive was extracted to a stable cache directory.
            fs::create_dir_all(&build_dir).expect("could not create build dir");
            for binding in ["jsapi.rs", "gluebindings.rs"] {
                let src = lib_dir.join(binding);
                let dst = build_dir.join(binding);
                if src.exists() && src != dst {
                    fs::copy(&src, &dst).unwrap_or_else(|e| {
                        panic!("Failed to copy {}: {e}", src.display());
                    });
                }
            }
        }
    }

    if build_from_source {
        fs::create_dir_all(&build_dir).expect("could not create build dir");
        // TODO: use this and remove `no-rust-unicode-bidi.patch`
        // cbindgen_bidi(&build_dir);
        build_spidermonkey(&build_dir);

        // Copy js-confdefs.h into dist/include so C++ consumers get it.
        let confdefs_src = join_path(&build_dir, "js/src/js-confdefs.h");
        let confdefs_dst = join_path(&build_dir, "dist/include/js-confdefs.h");
        fs::copy(&confdefs_src, &confdefs_dst).unwrap();

        build(&build_dir, BuildTarget::JSApi);
        build_bindings(&build_dir, BuildTarget::JSApi);
        build(&build_dir, BuildTarget::JSGlue);
        build_bindings(&build_dir, BuildTarget::JSGlue);

        // If this env variable is set, create the compressed tarball of spidermonkey.
        if env::var_os("MOZJS_CREATE_ARCHIVE").is_some() {
            archive::compress_static_lib(&build_dir)
                .expect("Failed to compress static lib binaries.");
        }
    }

    // Expose the SpiderMonkey headers to downstream crates.
    // Source builds produce headers at `dist/include/`; archives unpack them
    // to `include/`. Use whichever path exists.
    let include_dir = if lib_dir.join("include").exists() {
        lib_dir.join("include")
    } else {
        lib_dir.join("dist").join("include")
    };
    println!("cargo:include={}", include_dir.display());

    if env::var_os("MOZJS_FORCE_RERUN").is_none() {
        for var in ENV_VARS {
            println!("cargo:rerun-if-env-changed={}", var);
        }

        for entry in WalkDir::new("mozjs") {
            let entry = entry.unwrap();
            let path = entry.path();
            if !ignore(path) {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }

        for file in EXTRA_FILES {
            println!("cargo:rerun-if-changed={}", file);
        }
    }
}

fn build_spidermonkey(build_dir: &Path) {
    let target = env::var("TARGET").unwrap();
    let make;

    #[cfg(windows)]
    {
        let moztools = find_moztools(build_dir);

        let mut paths = Vec::new();
        paths.push(join_path(&moztools, "msys2/usr/bin"));
        paths.push(join_path(&moztools, "/bin"));
        paths.extend(env::split_paths(&env::var_os("PATH").unwrap()));
        env::set_var("PATH", &env::join_paths(paths).unwrap());

        // https://searchfox.org/mozilla-esr115/source/python/mozbuild/mozbuild/util.py#1396
        env::set_var("MOZILLABUILD", &moztools);

        make = OsStr::new("mozmake").to_os_string();
    }

    #[cfg(not(windows))]
    {
        make = find_make();
    }

    let mut cmd = Command::new(&make);

    // SM defaults to `~/.mozbuild` for storing state (mainly virtualenv related).
    // We default to a directory inside the build directory instead, since cargo
    // crates shouldn't write outside target, and it's better if `cargo clean` can
    // cleanup these artifacts.
    let mozbuild_state_path = env::var_os("MOZBUILD_STATE_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| build_dir.join("mozbuild-state"));
    cmd.env("MOZBUILD_STATE_PATH", &mozbuild_state_path);

    // Set key environment variables, such as AR, CC, CXX based on what `cc-rs`
    // would choose.
    for var_base in SM_TARGET_ENV_VARS {
        if let Some(value) = get_cc_rs_env_os(var_base) {
            cmd.env(var_base, value);
        }
    }

    // Tell python to not write bytecode cache files, since this will pollute
    // the source directory.
    cmd.env("PYTHONDONTWRITEBYTECODE", "1");

    let encoding_c_mem_include_dir = env::var("DEP_ENCODING_C_MEM_INCLUDE_DIR").unwrap();
    let mut cppflags = OsString::from(format!(
        "-I{} ",
        encoding_c_mem_include_dir.replace("\\", "/")
    ));

    if cfg!(all(feature = "libz-rs", feature = "libz-sys")) {
        panic!("Cannot enable both 'libz-rs' and 'libz-sys' features at the same time. Choose only one.");
    } else if cfg!(not(any(feature = "libz-rs", feature = "libz-sys"))) {
        panic!("Must enable one of the 'libz-rs' or 'libz-sys' features.");
    }

    if cfg!(feature = "libz-sys") {
        // add zlib.pc into pkg-config's search path
        // this is only needed when libz-sys builds zlib from source
        if let Ok(zlib_root_dir) = env::var("DEP_Z_ROOT") {
            let mut pkg_config_path = OsString::from(format!(
                "{}/lib/pkgconfig",
                zlib_root_dir.replace("\\", "/")
            ));
            if let Some(env_pkg_config_path) = get_cc_rs_env_os("PKG_CONFIG_PATH") {
                pkg_config_path.push(":");
                pkg_config_path.push(env_pkg_config_path);
            }
            cmd.env("PKG_CONFIG_PATH", &pkg_config_path);
            // If we are cross compiling, we have patched SM to use this env var instead of empty string
            cmd.env("TARGET_PKG_CONFIG_PATH", pkg_config_path);
        }

        if let Ok(include) = env::var("DEP_Z_INCLUDE") {
            write!(cppflags, "-I{} ", include.replace("\\", "/")).unwrap();
        }
    }

    cppflags.push(get_cc_rs_env_os("CPPFLAGS").unwrap_or_default());
    cmd.env("CPPFLAGS", cppflags);

    // With make 4.4 a new jobserver style was added, which cargo doesn't support yet.
    // Unfortunately, the old pipe jobserver that cargo exposes, has a new bug in 4.4,
    // which is exposed by spidermonkeys makefiles and makes compilation largely
    // single-threaded.
    // The workaround can be removed / adapted once cargo supports the new jobserver:
    // <https://github.com/rust-lang/cargo/issues/13483>
    if is_buggy_make_version() {
        // worst-case we'll get 2xNUM_JOBS jobs, since we will have two independant job servers
        let num_jobs = env::var("NUM_JOBS").expect("NUM_JOBS should be set by cargo");
        cmd.arg(format!("--jobs={num_jobs}"));
    } else {
        // Inherit the jobserver from cargo
        if let Some(makeflags) = env::var_os("CARGO_MAKEFLAGS") {
            cmd.env("MAKEFLAGS", makeflags);
        }
    }

    let mut cxxflags = vec![];

    if target.contains("apple") || target.contains("freebsd") || target.contains("ohos") {
        cxxflags.push(String::from("-stdlib=libc++"));
    }

    let base_cxxflags = env::var("CXXFLAGS").unwrap_or_default();
    let mut cxxflags = cxxflags.join(" ");
    cxxflags.push_str(&base_cxxflags);
    cmd.env("CXXFLAGS", cxxflags);

    let cargo_manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let result = cmd
        .args(&["-R", "-f"])
        .arg(cargo_manifest_dir.join("makefile.cargo"))
        .current_dir(&build_dir)
        .env("SRC_DIR", &cargo_manifest_dir.join("mozjs"))
        .env("NO_RUST_PANIC_HOOK", "1")
        .output()
        .expect(&format!("Failed to run `{:?}`", make));
    if !result.status.success() {
        println!(
            "stderr output:\n{}",
            String::from_utf8(result.stderr).unwrap()
        );
        let stdout = String::from_utf8(result.stdout).unwrap();
        println!("build output:\n{}", stdout,);
    }
    assert!(result.status.success());

    if target.contains("windows") {
        let mut make_static = cc::Build::new();
        make_static.out_dir(join_path(build_dir, "js/src/build"));
        fs::read_to_string(join_path(build_dir, "js/src/build/js_static_lib.list"))
            .unwrap()
            .lines()
            .map(String::from)
            .for_each(|obj| {
                make_static.object(obj);
            });
        make_static.compile("js_static");
    }

    link_static_lib_binaries(build_dir);
}

/*
fn cbindgen_bidi(build_dir: &Path) {
    /// Appends intl/bidi to `root`
    fn root_to_bidi(root: &Pah) -> PathBuf {
        root.join("intl").join("bidi")
    }
    let mozjs_sys_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());

    cbindgen::Builder::new()
      .with_crate(root_to_bidi(mozjs_sys_dir.join("mozjs")).join("rust").join("unicode-bidi-ffi"))
      .generate()
      .expect("Unable to generate bindings")
      .write_to_file(root_to_bidi(build_dir).join("unicode_bidi_ffi_generated.h"));
}
*/

fn is_buggy_make_version() -> bool {
    if let Ok(output) = Command::new("gmake")
        .arg("--help")
        .output()
        .or_else(|_| Command::new("make").arg("--help").output())
    {
        let Ok(output) = String::from_utf8(output.stdout) else {
            println!("cargo:warning=Output from make was not valid utf-8. Can't determine version");
            return false;
        };
        // --jobserver-style was added in Make 4.4, and hence can tell us if we have a version
        // of make that is incompatible with cargos pipe jobserver (in spidermonkey).
        output.contains("--jobserver-style")
    } else {
        println!("cargo:warning=Couldn't invoke make --help to determine make version");
        false
    }
}

fn build(build_dir: &Path, target: BuildTarget) {
    let mut build = cc::Build::new();
    build.cpp(true).file(target.path());

    // Suppress the automatic C++ stdlib link directives that the `cc` crate
    // emits via `cargo:rustc-flags`. We handle C++ stdlib linking ourselves
    // in `link_static_lib_binaries` to avoid adding the entire wasi-sysroot
    // lib directory to the linker search path (which can shadow Rust's libc.a).
    build.cpp_link_stdlib(None);

    let target_str = env::var("TARGET").unwrap_or_default();
    if target_str.contains("wasi") {
        // The cc crate has an unconditional WASI-specific code path that emits
        // `cargo:rustc-flags=-L {sysroot}/lib/{target} -lstatic=c++ -lstatic=c++abi`
        // when WASI_SYSROOT is set. This adds the full wasi-sysroot/lib directory
        // to the linker search path, causing its libc.a to shadow Rust's
        // self-contained libc.a (which provides __wasi_init_tp on newer toolchains).
        //
        // We temporarily unset WASI_SYSROOT during compile() to prevent this,
        // and pass --sysroot explicitly as a compiler flag so headers still resolve.
        if let Ok(sysroot) = env::var("WASI_SYSROOT") {
            build.flag(&format!("--sysroot={sysroot}"));
            env::remove_var("WASI_SYSROOT");
            // Defer compile to the end; restore WASI_SYSROOT afterward.
            for flag in cc_flags(false) {
                build.flag_if_supported(flag);
            }
            if let Ok(android_api) = env::var("ANDROID_API_LEVEL").as_deref() {
                build.define("__ANDROID_MIN_SDK_VERSION__", android_api);
            }
            build.flag(include_file_flag(build.get_compiler().is_like_msvc()));
            build.flag(&js_config_path(build_dir));
            for path in target.include_paths(build_dir) {
                build.include(path);
            }
            build.out_dir(build_dir).compile(target.output());
            env::set_var("WASI_SYSROOT", sysroot);
            return;
        }
    }

    for flag in cc_flags(false) {
        build.flag_if_supported(flag);
    }

    if let Ok(android_api) = env::var("ANDROID_API_LEVEL").as_deref() {
        build.define("__ANDROID_MIN_SDK_VERSION__", android_api);
    }

    build.flag(include_file_flag(build.get_compiler().is_like_msvc()));
    build.flag(&js_config_path(build_dir));

    for path in target.include_paths(build_dir) {
        build.include(path);
    }

    build.out_dir(build_dir).compile(target.output());
}

/// Invoke bindgen to produce raw FFI bindings for use from Rust.
///
/// To add or remove which functions, types, and variables get bindings
/// generated, see the `const` configuration variables in the `bindings` module.
fn build_bindings(build_dir: &Path, target: BuildTarget) {
    // By default, constructors, destructors and methods declared in .h files are inlined,
    // so their symbols aren't available. Adding the -fkeep-inlined-functions option
    // causes the jsapi library to bloat from 500M to 6G, so that's not an option.
    let mut config = CodegenConfig::all();
    config &= !CodegenConfig::CONSTRUCTORS;
    config &= !CodegenConfig::DESTRUCTORS;
    config &= !CodegenConfig::METHODS;

    let mut builder = bindgen::builder()
        .rust_target(minimum_rust_target())
        .header(target.path())
        // Translate every enum with the "rustified enum" strategy. We should
        // investigate switching to the "constified module" strategy, which has
        // similar ergonomics but avoids some potential Rust UB footguns.
        .rustified_enum(".*")
        .derive_partialeq(true)
        .size_t_is_usize(true)
        .enable_cxx_namespaces()
        .with_codegen_config(config)
        .clang_args(cc_flags(true));

    if env::var("TARGET").unwrap().contains("wasi") {
        let target = env::var("TARGET").unwrap();
        builder = builder
            .clang_arg("--sysroot")
            .clang_arg(env::var("WASI_SYSROOT").unwrap().to_string())
            .clang_arg(format!("--target={}", target));

        // System clang doesn't know about WASI's target-specific C++ include
        // paths. Add them explicitly so headers like <utility> can be found.
        if let Some(sdk) = wasi_sdk() {
            let sdk_path = PathBuf::from(sdk);
            for dir in [
                sdk_path.join(format!("share/wasi-sysroot/include/{}/noeh/c++/v1", target)),
                sdk_path.join(format!("share/wasi-sysroot/include/{}/c++/v1", target)),
                sdk_path.join("share/wasi-sysroot/include/c++/v1"),
            ] {
                if dir.exists() {
                    let dir_str = dir.display().to_string();
                    builder = builder.clang_arg("-isystem").clang_arg(dir_str);
                }
            }
        }
    }

    if target == BuildTarget::JSGlue {
        builder = builder
            .parse_callbacks(Box::new(JSGlueCargoCallbacks::default()))
            .allowlist_file(target.path())
            .allowlist_recursively(false);
    }

    for path in target.include_paths(build_dir) {
        builder = builder.clang_args(&["-I", &path]);
    }

    if let Some(flags) = get_cc_rs_env("CXXFLAGS") {
        for flag in flags.split_whitespace() {
            builder = builder.clang_arg(flag);
        }
    }

    if let Some(flags) = get_cc_rs_env("CLANGFLAGS") {
        for flag in flags.split_whitespace() {
            builder = builder.clang_arg(flag);
        }
    }

    let target_env = env::var("TARGET").unwrap();
    builder = builder.clang_args(&[
        include_file_flag(target_env.contains("windows")),
        &js_config_path(build_dir),
    ]);

    println!(
        "Generating bindings {:?} {}.",
        builder.command_line_flags(),
        bindgen::clang_version().full
    );

    for ty in target.unsafe_impl_sync_types() {
        builder = builder.raw_line(format!("unsafe impl Sync for root::{} {{}}", ty));
    }

    for ty in target.whitelist_types() {
        builder = builder.allowlist_type(ty);
    }

    for var in target.whitelist_vars() {
        builder = builder.allowlist_var(var);
    }

    for func in target.whitelist_functions() {
        builder = builder.allowlist_function(func);
    }

    for ty in target.blacklist_types() {
        builder = builder.blocklist_type(ty);
    }

    for func in target.blacklist_functions() {
        builder = builder.blocklist_function(func);
    }

    for ty in target.opaque_types() {
        builder = builder.opaque_type(ty);
    }

    for &(module, raw_line) in target.module_raw_lines() {
        builder = builder.module_raw_line(module, raw_line);
    }

    let bindings = builder.generate().expect("Should generate bindings OK");

    bindings
        .write_to_file(build_dir.join(target.output_bindings()))
        .expect("Should write bindings to file OK");
}

fn link_static_lib_binaries(build_dir: &Path) {
    let target = env::var("TARGET").unwrap();
    println!(
        "cargo:rustc-link-search=native={}",
        join_path(build_dir, "js/src/build").display()
    );
    println!("cargo:rustc-link-lib=static=js_static"); // Must come before c++

    if target.contains("windows") {
        println!("cargo:rustc-link-lib=winmm");
        println!("cargo:rustc-link-lib=psapi");
        println!("cargo:rustc-link-lib=user32");
        println!("cargo:rustc-link-lib=Dbghelp");
        println!("cargo:rustc-link-lib=advapi32");
    } else if target.contains("ohos") {
        println!("cargo:rustc-link-lib=hilog_ndk.z");
    }
    if let Some(cxxstdlib) = env::var("CXXSTDLIB").ok() {
        println!("cargo:rustc-link-lib={cxxstdlib}");
    } else if target.contains("apple") || target.contains("freebsd") || target.contains("ohos") {
        println!("cargo:rustc-link-lib=c++");
    } else if target.contains("windows") && target.contains("gnu") {
        println!("cargo:rustc-link-lib=stdc++");
    } else if target.contains("wasi") {
        let cxx_dir = build_dir.join("wasi-cxx-libs");
        if let Some(sdk) = wasi_sdk() {
            // Try the exact target triple first, then fall back to alternative
            // sysroot lib paths used by different wasi-sdk versions.
            let sdk_path = Path::new(&sdk);
            let candidates = [
                sdk_path.join(format!("share/wasi-sysroot/lib/{target}")),
                sdk_path.join(format!("share/wasi-sysroot/lib/{target}/noeh")),
                sdk_path.join("share/wasi-sysroot/lib/wasm32-wasi"),
                sdk_path.join("share/wasi-sysroot/lib/wasm32-wasip1"),
                sdk_path.join("share/wasi-sysroot/lib/wasm32-wasip2"),
                sdk_path.join("share/wasi-sysroot/lib/wasm32-wasip2/noeh"),
            ];
            let sysroot_lib = candidates.iter().find(|p| p.join("libc++.a").exists());
            // Copy only the C++ libraries to the build directory instead of adding
            // the entire sysroot lib path. The sysroot also contains libc.a, which
            // can shadow the Rust sysroot's libc.a and cause missing symbols
            // (e.g. __wasi_init_tp) on newer Rust toolchains.
            let _ = fs::create_dir_all(&cxx_dir);
            if let Some(sysroot_lib) = sysroot_lib {
                for lib in &["libc++.a", "libc++abi.a"] {
                    let src = sysroot_lib.join(lib);
                    let dst = cxx_dir.join(lib);
                    if src.exists() {
                        let _ = fs::copy(&src, &dst);
                    }
                }
            }
            println!("cargo:rustc-link-search=native={}", cxx_dir.display());
        } else if cxx_dir.join("libc++.a").exists() && cxx_dir.join("libc++abi.a").exists() {
            // No WASI SDK available; use libs from the prebuilt archive.
            println!("cargo:rustc-link-search=native={}", cxx_dir.display());
        }
        println!("cargo:rustc-link-lib=static=c++");
        println!("cargo:rustc-link-lib=static=c++abi");
    } else if !target.contains("windows") {
        println!("cargo:rustc-link-lib=stdc++")
    }
}

fn link_bindgen_static_lib_binaries(build_dir: &Path) {
    println!("cargo:rustc-link-search=native={}", build_dir.display());
    println!("cargo:rustc-link-lib=static=jsapi");
    println!("cargo:rustc-link-lib=static=jsglue");
}

/// Check env variable conditions to decide if we need to link pre-built archive first.
/// And then return bool value to notify if we need to build from source instead.
fn should_build_from_source() -> bool {
    if env::var_os("MOZJS_FROM_SOURCE").is_some() {
        println!("Environment variable MOZJS_FROM_SOURCE is set. Building from source directly.");
        true
    } else if env::var_os("MOZJS_CREATE_ARCHIVE").is_some() {
        println!(
            "Environment variable MOZJS_CREATE_ARCHIVE is set. Building from source directly."
        );
        true
    } else if env::var_os("MOZJS_ARCHIVE").is_some() {
        false
    } else if env::var_os("CARGO_FEATURE_INTL").is_none() {
        println!("intl feature is disabled. Building from source directly.");
        true
    } else if !env::var_os("CARGO_FEATURE_JIT").is_some() {
        println!("jit feature is NOT enabled. Building from source directly.");
        true
    } else if env::var_os("CARGO_FEATURE_JITSPEW").is_some() {
        println!("jitspew feature is enabled. Building from source directly.");
        true
    } else {
        false
    }
}

/// Returns the Rust version bindgen should target
fn minimum_rust_target() -> RustTarget {
    match RustTarget::stable(80, 0) {
        Ok(target) => target,
        Err(e) => panic!("Unsupported: {e}"),
    }
}

fn cc_flags(bindgen: bool) -> Vec<&'static str> {
    let mut flags = Vec::new();

    let target = env::var("TARGET").unwrap();

    if target.contains("windows") {
        if bindgen {
            flags.push("--driver-mode=cl");
        }

        flags.extend(&[
            "-std:c++17",
            "-Zi",
            "-GR-",
            "-DWIN32",
            // Don't use reinterpret_cast() in offsetof(),
            // since it's not a constant expression, so can't
            // be used in static_assert().
            "-D_CRT_USE_BUILTIN_OFFSETOF",
        ]);
    } else {
        flags.extend(&[
            "-std=gnu++17",
            "-std=c++17",
            "-xc++",
            "-fPIC",
            "-fno-rtti",
            "-fno-sized-deallocation",
            "-Wno-c++0x-extensions",
            "-Wno-return-type-c-linkage",
            "-Wno-unused-parameter",
            "-Wno-invalid-offsetof",
            "-Wno-unused-private-field",
        ]);

        if env::var_os("CARGO_FEATURE_PROFILEMOZJS").is_some() {
            flags.push("-fno-omit-frame-pointer");
        }

        if target.contains("wasi") {
            // Unconditionally target p1 for now. Even if the application
            // targets p2, an adapter will take care of it.
            // flags.push("--target=wasm32-wasip1");

            flags.push("-fvisibility=default");
            flags.push("-D_WASI_EMULATED_GETPID");
        }
    }

    flags.extend(&["-DSTATIC_JS_API", "-DRUST_BINDGEN"]);
    if env::var_os("CARGO_FEATURE_DEBUGMOZJS").is_some() {
        flags.extend(&["-DJS_GC_ZEAL", "-DDEBUG", "-DJS_DEBUG"]);

        if !bindgen {
            let creating_archive = env::var_os("MOZJS_CREATE_ARCHIVE").is_some();
            if creating_archive {
                // When creating prebuilt archives, compile with -O3 and suppress
                // debug info. Consumers only need the debug assertions; symbol
                // table entries (function names) are retained by the post-build
                // strip step so stack traces remain readable.
                if !target.contains("windows") {
                    flags.push("-O3");
                    flags.push("-g0");
                }
            } else if target.contains("windows") {
                flags.push("-Od");
            } else {
                flags.extend(&["-g", "-O0"]);
            }
        }
    } else if target.contains("wasi") {
        flags.push("-flto=thin");
    }

    let is_apple = target.contains("apple");
    let is_freebsd = target.contains("freebsd");
    let is_ohos = target.contains("ohos");

    if is_apple || is_freebsd || is_ohos {
        flags.push("-stdlib=libc++");
    }

    flags
}

fn include_file_flag(msvc_like: bool) -> &'static str {
    if msvc_like {
        "-FI"
    } else {
        "-include"
    }
}

fn js_config_path(build_dir: &Path) -> String {
    build_dir
        .join("js")
        .join("src")
        .join("js-confdefs.h")
        .display()
        .to_string()
}

fn wasi_sdk() -> Option<OsString> {
    if env::var("TARGET").unwrap().contains("wasi") {
        get_cc_rs_env_os("WASI_SDK_PATH")
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BuildTarget {
    JSApi,
    JSGlue,
}

impl BuildTarget {
    fn path(self) -> &'static str {
        match self {
            BuildTarget::JSApi => "./src/jsapi.cpp",
            BuildTarget::JSGlue => "./src/jsglue.cpp",
        }
    }

    fn output(self) -> &'static str {
        match self {
            BuildTarget::JSApi => "jsapi",
            BuildTarget::JSGlue => "jsglue",
        }
    }

    fn output_bindings(self) -> &'static str {
        match self {
            BuildTarget::JSApi => "jsapi.rs",
            BuildTarget::JSGlue => "gluebindings.rs",
        }
    }

    fn include_paths(self, build_dir: &Path) -> Vec<String> {
        let mut paths = Vec::with_capacity(2);
        paths.push(build_dir.join("dist").join("include").display().to_string());
        if self == BuildTarget::JSApi {
            paths.push(build_dir.join("js").join("src").display().to_string());
        }
        paths
    }
}

/// Customization of [`bindgen::CargoCallbacks`]
///
/// This accounts for generated header files, to prevent needless rebuilds
#[derive(Debug, Default)]
struct JSGlueCargoCallbacks;

impl ParseCallbacks for JSGlueCargoCallbacks {
    fn header_file(&self, filename: &str) {
        println!("cargo:rerun-if-changed={}", filename);
    }
    fn include_file(&self, filename: &str) {
        // These header files are generated by the build-script
        // so cargo checking for changes would only cause needless rebuilds.
        if !filename.contains("dist/include") {
            println!("cargo:rerun-if-changed={}", filename);
        }
    }

    fn read_env_var(&self, key: &str) {
        println!("cargo:rerun-if-env-changed={}", key);
    }
}

#[cfg(windows)]
fn cargo_target_dir(mut dir: &Path) -> PathBuf {
    while let Some(target_dir) = dir.parent() {
        if target_dir.file_name().unwrap().to_string_lossy() == "target" {
            return target_dir.to_path_buf();
        }
        dir = target_dir;
    }
    panic!("$OUT_DIR is not in target");
}

#[cfg(windows)]
fn find_moztools(build_dir: &Path) -> PathBuf {
    if let Some(moztools) = env::var_os("MOZTOOLS_PATH") {
        return PathBuf::from(moztools);
    }

    let cargo_target_dir = cargo_target_dir(build_dir);
    let moztools_path = join_path(
        &cargo_target_dir,
        &format!("dependencies/moztools/{MOZTOOLS_VERSION}"),
    );

    if moztools_path.exists() {
        return moztools_path;
    }

    // For now, we also support mozilla build
    if let Some(moz_build) = env::var_os("MOZILLABUILD").or_else(|| env::var_os("MOZILLA_BUILD")) {
        return PathBuf::from(moz_build);
    }

    panic!(
        "MozTools or MozillaBuild not found!\n \
                Follow instructions on: https://github.com/servo/mozjs?tab=readme-ov-file#windows"
    );
}

#[cfg(not(windows))]
fn find_make() -> OsString {
    if let Some(make) = env::var_os("MAKE") {
        return make;
    }

    match Command::new("gmake").args(&["--version"]).status() {
        Ok(gmake) if gmake.success() => OsStr::new("gmake").to_os_string(),
        _ => OsStr::new("make").to_os_string(),
    }
}

/// Rerun this build script if files under mozjs/ changed, unless this returns true.
/// Keep this in sync with .gitignore
fn ignore(path: &Path) -> bool {
    // Python pollutes a bunch of source directories with pyc and so files,
    // making cargo believe that the crate needs a rebuild just because a
    // directory's mtime changed.
    if path.is_dir() {
        return true;
    }

    if path.ends_with("js/src/configure") {
        return true;
    }

    let ignored_extensions = ["pyc", "o", "so", "dll", "dylib"];

    path.extension().map_or(false, |extension| {
        ignored_extensions
            .iter()
            .any(|&ignored| extension == ignored)
    })
}

impl BuildTarget {
    /// Types for which we should implement `Sync`.
    fn unsafe_impl_sync_types(self) -> &'static [&'static str] {
        match self {
            BuildTarget::JSApi => &[
                "JSClass",
                "JSFunctionSpec",
                "JSNativeWrapper",
                "JSPropertySpec",
                "JSTypedMethodJitInfo",
            ],
            BuildTarget::JSGlue => &[],
        }
    }

    /// Types which we want to generate bindings for (and every other type they
    /// transitively use).
    fn whitelist_types(self) -> &'static [&'static str] {
        match self {
            BuildTarget::JSApi => &["JS.*", "js::.*", "mozilla::.*"],
            BuildTarget::JSGlue => &[],
        }
    }

    /// Global variables we want to generate bindings to.
    fn whitelist_vars(self) -> &'static [&'static str] {
        match self {
            BuildTarget::JSApi => &[
                "JS::FalseHandleValue",
                "JS::NullHandleValue",
                "JS::TrueHandleValue",
                "JS::UndefinedHandleValue",
                "JSCLASS_.*",
                "JSFUN_.*",
                "JSITER_.*",
                "JSPROP_.*",
                "JS_.*",
                "js::Proxy.*",
            ],
            BuildTarget::JSGlue => &[],
        }
    }

    /// Functions we want to generate bindings to.
    fn whitelist_functions(self) -> &'static [&'static str] {
        match self {
            BuildTarget::JSApi => &[
                "glue::.*",
                "JS::.*",
                "js::.*",
                "JS_.*",
                "JS_DeprecatedStringHasLatin1Chars",
            ],
            BuildTarget::JSGlue => &[],
        }
    }

    /// Types for which we should NEVER generate bindings, even if it is used within
    /// a type or function signature that we are generating bindings for.
    ///
    /// Types that have generic arguments must be here or else, bindgen does not generate <T>
    /// as it treats them as opaque types.
    fn blacklist_types(self) -> &'static [&'static str] {
        match self {
            BuildTarget::JSApi => &[
                // We'll be using libc::FILE.
                "FILE",
                // We provide our own definition because we need to express trait bounds in
                // the definition of the struct to make our Drop implementation correct.
                "JS::Heap",
                // We provide our own definition because SM's use of templates
                // is more than bindgen can cope with.
                "JS::Rooted",
                // We don't need them and bindgen doesn't like them.
                "JS::StackGCVector.*",
                "JS::RootedVector_Vec",
                "JS::RootedVector_Base",
                "JS::HandleVector",
                "JS::MutableHandleVector",
                "JS::Rooted.*Vector",
                "JS::RootedValueArray",
                "js::ProfilingStackFrame.*",
                // Classes that we don't use, and that we cannot generate their
                // types properly from bindgen, so we'll skip them for now.
                "JS::dbg::Builder",
                "JS::dbg::Builder_BuiltThing",
                "JS::dbg::Builder_Object",
                "JS::dbg::Builder_Object_Base",
                "JS::dbg::BuilderOrigin",
                "JS::ExpandoAndGeneration",
                "JS::RootedTuple",
                "mozilla::external::AtomicRefCounted",
                "mozilla::ProfilerStringView",
                "mozilla::ProfilerString8View",
                "mozilla::ProfilerString16View",
            ],
            BuildTarget::JSGlue => &[
                "JS::.*",
                "already_AddRefed",
                // we don't want it null
                "EncodedStringCallback",
            ],
        }
    }

    /// Functions we do not want to generate bindings to.
    fn blacklist_functions(self) -> &'static [&'static str] {
        match self {
            BuildTarget::JSApi => &[
                "JS::CopyAsyncStack",
                "JS::CreateError",
                "JS::DecodeMultiStencilsOffThread",
                "JS::DecodeStencilOffThread",
                "JS::DescribeScriptedCaller",
                "JS::EncodeStencil",
                "JS::FinishDecodeMultiStencilsOffThread",
                "JS::FinishIncrementalEncoding",
                "JS::FromPropertyDescriptor",
                "JS::GetExceptionCause",
                "JS::GetModulePrivate",
                "JS::GetOptimizedEncodingBuildId",
                "JS::GetPromiseResult",
                "JS::GetRegExpFlags",
                "JS::GetScriptPrivate",
                "JS::GetScriptTranscodingBuildId",
                "JS::GetScriptedCallerPrivate",
                "JS::MaybeGetScriptPrivate",
                "JS::NewArrayBufferWithContents",
                "JS::NewExternalArrayBuffer",
                "JS::dbg::FireOnGarbageCollectionHook",
                "JS_EncodeStringToUTF8BufferPartial",
                "JS_GetEmptyStringValue",
                "JS_GetErrorType",
                "JS_GetOwnPropertyDescriptorById",
                "JS_GetOwnPropertyDescriptor",
                "JS_GetOwnUCPropertyDescriptor",
                "JS_GetPropertyDescriptorById",
                "JS_GetPropertyDescriptor",
                "JS_GetReservedSlot",
                "JS_GetUCPropertyDescriptor",
                "JS_NewLatin1String",
                "JS_NewUCStringDontDeflate",
                "JS_NewUCString",
                "JS_PCToLineNumber",
                "js::AppendUnique",
                "js::SetPropertyIgnoringNamedGetter",
                "std::.*",
            ],
            BuildTarget::JSGlue => &[],
        }
    }

    /// Types that should be treated as an opaque blob of bytes whenever they show
    /// up within a whitelisted type.
    ///
    /// These are types which are too tricky for bindgen to handle, and/or use C++
    /// features that don't have an equivalent in rust, such as partial template
    /// specialization.
    fn opaque_types(self) -> &'static [&'static str] {
        match self {
            BuildTarget::JSApi => &[
                "JS::EnvironmentChain",
                "JS::PersistentRooted.*",
                "JS::detail::CallArgsBase",
                "js::detail::UniqueSelector.*",
                "mozilla::BufferList",
                "mozilla::Maybe.*",
                "mozilla::UniquePtr.*",
                "mozilla::Variant",
                "mozilla::Hash.*",
                "mozilla::detail::Hash.*",
                "RefPtr_Proxy.*",
                "std::.*",
                "mozilla::baseprofiler::BaseProfilerProcessId",
                "mozilla::baseprofiler::BaseProfilerThreadId",
                "mozilla::MarkerThreadId",
            ],
            BuildTarget::JSGlue => &[
                "JS::Auto.*Impl",
                "JS::PersistentRooted.*",
                "JS::detail::CallArgsBase.*",
                "js::detail::UniqueSelector.*",
                "mozilla::BufferList",
                "mozilla::Maybe.*",
                "mozilla::UniquePtr.*",
                "mozilla::Variant",
                "mozilla::Hash.*",
                "mozilla::detail::Hash.*",
                "RefPtr_Proxy.*",
            ],
        }
    }

    /// Raw lines that go at the start of each module.
    fn module_raw_lines(self) -> &'static [(&'static str, &'static str)] {
        match self {
            BuildTarget::JSApi => &[
                ("root", "pub type FILE = ::libc::FILE;"),
                ("root::JS", "pub type Heap<T> = crate::jsgc::Heap<T>;"),
                ("root::JS", "pub type Rooted<T> = crate::jsgc::Rooted<T>;"),
                ("root::JS", "pub type StackGCVector<T, AllocPolicy> = crate::jsgc::StackGCVector<T, AllocPolicy>;"),
            ],
            BuildTarget::JSGlue => &[
                ("root", "pub(crate) use crate::jsapi::*;"),
                ("root", "pub use crate::glue::EncodedStringCallback;"),
                ("root::js", "pub(crate) use crate::jsapi::js::*;"),
                ("root::mozilla", "pub(crate) use crate::jsapi::mozilla::*;"),
                ("root::JS", "pub(crate) use crate::jsapi::JS::*;"),
            ],
        }
    }
}

mod archive {
    use super::{get_cc_rs_env_os, join_path};

    use flate2::read::GzDecoder;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::env::VarError;
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::LazyLock;
    use std::time::Instant;
    use std::{env, fs};
    use tar::Archive;

    // Get cargo target directory. There's no env variable for build script yet.
    // See https://github.com/rust-lang/cargo/issues/9661 for more info.
    fn get_cargo_target_dir(build_dir: &Path) -> Option<&Path> {
        let skip_triple = env::var_os("TARGET").unwrap() == env::var_os("HOST").unwrap();
        let skip_parent_dirs = if skip_triple { 5 } else { 6 };
        let mut current = build_dir;
        for _ in 0..skip_parent_dirs {
            current = current.parent()?;
        }

        Some(current)
    }

    /// Returns a stable cache directory for downloaded and extracted archives.
    ///
    /// Uses `$CARGO_HOME/mozjs/v{version}/` so that each mozjs-sys version
    /// gets its own cache subdirectory, and version bumps naturally invalidate
    /// stale caches.
    fn cache_dir() -> PathBuf {
        let cargo_home = env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = env::var_os("HOME")
                    .or_else(|| env::var_os("USERPROFILE"))
                    .expect("Neither CARGO_HOME, HOME, nor USERPROFILE is set");
                PathBuf::from(home).join(".cargo")
            });
        let version = env::var("CARGO_PKG_VERSION").unwrap();
        cargo_home.join("mozjs").join(format!("v{version}"))
    }

    /// Decompress the archive into a stable cache directory and return its path.
    ///
    /// Extracts to `$CARGO_HOME/mozjs/v{version}/{archive_stem}/` so that
    /// repeated builds with different `OUT_DIR` hashes reuse the same
    /// extraction. The caller can point link/include directives at the
    /// returned path directly.
    pub(crate) fn decompress_static_lib(archive_path: &Path) -> Result<PathBuf, std::io::Error> {
        // Determine the extraction cache path based on the archive filename.
        let archive_name = archive_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown");
        let extract_name = archive_name.strip_suffix(".tar.gz").unwrap_or(archive_name);
        let extract_cache = cache_dir().join(extract_name);
        let marker = extract_cache.join(".complete");

        if !marker.exists() {
            // Clean up any partial extraction from a previous interrupted build.
            let _ = fs::remove_dir_all(&extract_cache);
            fs::create_dir_all(&extract_cache)?;

            let tar_gz = File::open(archive_path)?;
            let tar = GzDecoder::new(tar_gz);
            let mut archive = Archive::new(tar);
            archive.unpack(&extract_cache)?;

            // Mark extraction complete so we skip it on subsequent builds.
            File::create(&marker)?;
        }

        Ok(extract_cache)
    }

    /// Compress spidermonkey build into a tarball with necessary static binaries and bindgen wrappers.
    pub(crate) fn compress_static_lib(build_dir: &Path) -> Result<(), std::io::Error> {
        let target = env::var("TARGET").unwrap();
        let target_dir = get_cargo_target_dir(build_dir).unwrap().display();
        let tar_gz = File::create(format!("{}/{}", target_dir, archive()))?;
        let enc = GzEncoder::new(tar_gz, Compression::default());
        let mut tar = tar::Builder::new(enc);

        // Bundle the dist/include directory for C++ consumers.
        tar.append_dir_all("include", join_path(build_dir, "dist/include"))?;

        if target.contains("windows") {
            // This is the static library of spidermonkey.
            tar.append_file(
                "js/src/build/js_static.lib",
                &mut File::open(join_path(build_dir, "js/src/build/js_static.lib"))?,
            )?;

            // The bindgen binaries and generated rust files for mozjs.
            tar.append_file(
                "jsapi.lib",
                &mut File::open(join_path(build_dir, "jsapi.lib"))?,
            )?;
            tar.append_file(
                "jsglue.lib",
                &mut File::open(join_path(build_dir, "jsglue.lib"))?,
            )?;

            tar.append_file(
                "jsapi.rs",
                &mut File::open(join_path(build_dir, "jsapi.rs"))?,
            )?;
            tar.append_file(
                "gluebindings.rs",
                &mut File::open(join_path(build_dir, "gluebindings.rs"))?,
            )?;
        } else {
            // Strip debug info from all static libraries before archiving
            // for debug builds. Release builds for WASI are built with
            // `--lto=thin` and contain LLVM bitcode, for which debug symbols
            // can't be stripped.
            let strip_libs: Vec<PathBuf> = if target.contains("wasi") {
                if env::var_os("CARGO_FEATURE_DEBUGMOZJS").is_some() {
                    // jsapi/jsglue are compiled with -g0 (cc_flags) so only
                    // libjs_static.a carries debug info that needs stripping.
                    vec![join_path(build_dir, "js/src/build/libjs_static.a")]
                } else {
                    vec![]
                }
            } else {
                vec![
                    join_path(build_dir, "js/src/build/libjs_static.a"),
                    join_path(build_dir, "libjsapi.a"),
                    join_path(build_dir, "libjsglue.a"),
                ]
            };
            // Use WASI-SDK's llvm-strip for WASI targets, and host strip for native targets.
            let strip_bin: std::ffi::OsString = if target.contains("wasi") {
                super::wasi_sdk()
                    .map(|sdk| PathBuf::from(sdk).join("bin/llvm-strip").into_os_string())
                    .unwrap_or_else(|| "llvm-strip".into())
            } else {
                get_cc_rs_env_os("STRIP").unwrap_or_else(|| "strip".into())
            };
            for lib in &strip_libs {
                let mut strip = Command::new(&strip_bin);
                if target.contains("apple") {
                    strip.arg("-S");
                } else {
                    strip.arg("--strip-debug");
                }
                let status = strip.arg(lib).status()?;
                assert!(status.success());
            }

            // This is the static library of spidermonkey.
            tar.append_file(
                "js/src/build/libjs_static.a",
                &mut File::open(join_path(build_dir, "js/src/build/libjs_static.a"))?,
            )?;

            // The bindgen binaries and generated rust files for mozjs.
            tar.append_file(
                "libjsapi.a",
                &mut File::open(join_path(build_dir, "libjsapi.a"))?,
            )?;
            tar.append_file(
                "libjsglue.a",
                &mut File::open(join_path(build_dir, "libjsglue.a"))?,
            )?;

            tar.append_file(
                "jsapi.rs",
                &mut File::open(join_path(build_dir, "jsapi.rs"))?,
            )?;
            tar.append_file(
                "gluebindings.rs",
                &mut File::open(join_path(build_dir, "gluebindings.rs"))?,
            )?;
        }

        // Include wasi-cxx-libs for WASI targets so downstream consumers
        // don't need a WASI SDK installation just to link.
        if target.contains("wasi") {
            let cxx_dir = build_dir.join("wasi-cxx-libs");
            for lib in &["libc++.a", "libc++abi.a"] {
                let src = cxx_dir.join(lib);
                if src.exists() {
                    tar.append_file(format!("wasi-cxx-libs/{lib}"), &mut File::open(&src)?)?;
                }
            }
        }

        Ok(())
    }

    /// Returns name of libmozjs archive
    pub(crate) fn archive() -> String {
        let target = env::var("TARGET").unwrap();
        let features = if env::var_os("CARGO_FEATURE_DEBUGMOZJS").is_some() {
            "-debugmozjs"
        } else {
            ""
        };
        format!("libmozjs-{target}{features}.tar.gz")
    }

    static ATTESTATION_AVAILABLE: LazyLock<bool> = LazyLock::new(|| {
        Command::new("gh")
            .arg("attestation")
            .arg("--help")
            .output()
            .is_ok_and(|output| output.status.success())
    });

    enum AttestationType {
        /// Fallback to compiling from source on failure
        Lenient,
        /// Abort the build on failure
        Strict,
    }

    enum ArtifactAttestation {
        /// Do not verify the attestation artifact.
        Disabled,
        /// Verify the attestation artifact
        Enabled(AttestationType),
    }

    impl ArtifactAttestation {
        const ENV_VAR_NAME: &'static str = "MOZJS_ATTESTATION";

        fn from_env_str(value: &str) -> Self {
            match value {
                "0" | "off" | "false" => ArtifactAttestation::Disabled,
                "1" | "on" | "true" | "lenient" => {
                    ArtifactAttestation::Enabled(AttestationType::Lenient)
                }
                "2" | "strict" | "force" => ArtifactAttestation::Enabled(AttestationType::Strict),
                other => {
                    println!(
                        "cargo:warning=`{}` set to unsupported value: {other}",
                        Self::ENV_VAR_NAME
                    );
                    ArtifactAttestation::Enabled(AttestationType::Lenient)
                }
            }
        }

        fn from_env() -> Self {
            match env::var(Self::ENV_VAR_NAME) {
                Ok(value) => {
                    let lower = value.to_lowercase();
                    return Self::from_env_str(&lower);
                }
                Err(VarError::NotPresent) => {}
                Err(VarError::NotUnicode(_)) => {
                    println!(
                        "cargo:warning={} value must be valid unicode.",
                        Self::ENV_VAR_NAME
                    );
                }
            }
            ArtifactAttestation::Disabled
        }
    }

    /// Returns the GitHub repository slug (e.g. `servo/mozjs`) to use for
    /// downloading archives and verifying attestations.
    ///
    /// Resolution order:
    /// 1. `MOZJS_REPO` environment variable (explicit override)
    /// 2. `CARGO_PKG_REPOSITORY` (baked into the crate at publish time, or
    ///    inherited from the workspace `Cargo.toml` for git dependencies)
    /// 3. Falls back to `servo/mozjs`
    fn repo_slug() -> String {
        if let Ok(repo) = env::var("MOZJS_REPO") {
            return repo;
        }

        // Try to extract "owner/repo" from CARGO_PKG_REPOSITORY, which is set
        // by Cargo from the `repository` field in Cargo.toml. This is baked in
        // at publish time for crates.io, and comes from the fork's Cargo.toml
        // for git dependencies.
        if let Ok(url) = env::var("CARGO_PKG_REPOSITORY") {
            // Handle URLs like "https://github.com/owner/repo" or
            // "https://github.com/owner/repo/" with optional trailing slash.
            if let Some(path) = url.strip_prefix("https://github.com/") {
                let path = path.trim_end_matches('/');
                // Validate it looks like "owner/repo" (exactly one slash).
                if path.contains('/') && path.matches('/').count() == 1 && !path.starts_with('/') {
                    return path.to_string();
                }
            }
        }

        "servo/mozjs".to_string()
    }

    /// Use GitHub artifact attestation to verify the artifact is not corrupt.
    fn attest_artifact(kind: AttestationType, archive_path: &Path) -> Result<(), std::io::Error> {
        let start = Instant::now();
        if !*ATTESTATION_AVAILABLE {
            println!(
                "cargo:warning=Artifact attestation enabled, but not available. \
                     Please refer to the documentation for available values for {}",
                ArtifactAttestation::ENV_VAR_NAME
            );
        }
        let mut attestation_cmd = Command::new("gh");
        attestation_cmd
            .arg("attestation")
            .arg("verify")
            .arg(&archive_path)
            .arg("-R")
            .arg(repo_slug());

        let attestation_duration = start.elapsed();
        eprintln!(
            "Artifact evaluation took {} ms",
            attestation_duration.as_millis()
        );

        if let Err(output) = attestation_cmd.output() {
            println!("cargo:warning=Failed to verify the artifact downloaded from CI: {output:?}");
            // Remove the file so the build-script will redownload next time.
            let _ = fs::remove_file(&archive_path).inspect_err(|e| {
                println!("cargo:warning=Failed to delete archive: {e}");
            });
            match kind {
                AttestationType::Strict => panic!("Artifact verification failed!"),
                AttestationType::Lenient => {
                    return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
                }
            }
        }
        Ok(())
    }

    fn curl_download(url: &str, dest: &Path) -> Result<(), std::io::Error> {
        eprintln!("Downloading prebuilt mozjs static library from {url}");
        let start = Instant::now();
        if !Command::new("curl")
            .args(["-L", "-f", "-s", "-o"])
            .arg(dest)
            .arg(url)
            .status()?
            .success()
        {
            let _ = fs::remove_file(dest);
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        eprintln!("Download finished in {} ms", start.elapsed().as_millis());
        Ok(())
    }

    /// Download a specific URL with cURL to the cache directory.
    ///
    /// The filename is taken from the last path component of the URL.
    pub(crate) fn download_url(url: &str) -> Result<PathBuf, std::io::Error> {
        let filename = url.rsplit('/').next().unwrap_or("archive.tar.gz");
        let cache = cache_dir();
        fs::create_dir_all(&cache)?;
        let archive_path = cache.join(filename);

        if !archive_path.exists() {
            curl_download(url, &archive_path)?;
        }

        Ok(archive_path)
    }

    /// Download the SpiderMonkey archive with cURL using the provided base URL. If it's None,
    /// it will use the release page of the repository specified by `MOZJS_REPO` (defaulting
    /// to `servo/mozjs`).
    ///
    /// The archive is downloaded to a stable cache directory under `$CARGO_HOME/mozjs/`
    /// so that rebuilds with a different `OUT_DIR` hash don't re-download.
    pub(crate) fn download_archive(base: Option<&str>) -> Result<PathBuf, std::io::Error> {
        let default_base = format!("https://github.com/{}/releases", repo_slug());
        let base = base.unwrap_or(&default_base);
        let version = env::var("CARGO_PKG_VERSION").unwrap();

        let cache = cache_dir();
        fs::create_dir_all(&cache)?;
        let archive_path = cache.join(&archive());

        if !archive_path.exists() {
            let url = format!("{base}/download/mozjs-sys-v{version}/{}", archive());
            curl_download(&url, &archive_path)?;
            let attestation = ArtifactAttestation::from_env();
            if let ArtifactAttestation::Enabled(kind) = attestation {
                attest_artifact(kind, &archive_path)?;
            }
        }

        Ok(archive_path)
    }
}

/// Joins paths component by component to reduce mixing of `\` and `/` in windows paths.
fn join_path(base: &Path, additional: &str) -> PathBuf {
    let mut base = PathBuf::from(base);
    for component in additional
        .trim_start_matches('/')
        .trim_end_matches('/')
        .split("/")
    {
        base.push(component);
    }
    base
}

/// Returns the value `cc-rs` would use for `var_base`
///
/// Since we build parts of our code without cc-rs by directly invoking spidermonkey,
/// we should first adjust key environment variables like `CC`, `CXX`, `AR` etc. to
/// have the values that users of `cc-rs` would expect.
///
/// Adapted from https://github.com/rust-lang/cc-rs/blob/3ba23569a623074748a3030f382afd22483555df/src/lib.rs#L3617
fn get_cc_rs_env(var_base: &str) -> Option<String> {
    get_cc_rs_env_os(var_base).map(|val| val.to_str().expect("Not a valid string.").to_string())
}

/// Like `get_cc_rs_env()` but returns the OsString value.
fn get_cc_rs_env_os(var_base: &str) -> Option<OsString> {
    fn get_env(var: &str) -> Option<OsString> {
        println!("cargo:rerun-if-env-changed={}", var);
        let value = env::var_os(var)?;
        Some(value)
    }

    let target = env::var("TARGET").expect("Cargo should set TARGET");
    // `cc-rs` does `if host == target { "HOST" } else { "TARGET" }`, which is not
    // correct when cross-compiling to the same target-triple (e.g. different sysroot).
    // For mozjs, we should be correct to always use the target compiler, as it seems
    // very unlikely that anybody would use mozjs in build-tooling.
    let kind = "TARGET";
    let target_u = target.replace('-', "_");

    get_env(&format!("{}_{}", var_base, target))
        .or_else(|| get_env(&format!("{}_{}", var_base, target_u)))
        .or_else(|| get_env(&format!("{}_{}", kind, var_base)))
        .or_else(|| get_env(var_base))
}
