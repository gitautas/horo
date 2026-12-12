//! libvpx (VP8) for the `media` feature, built from `third_party/libvpx`
//! (a submodule pinned to v1.17.0, the version `src/video_ffi.rs` was
//! generated from) and linked statically, so the app carries its own and
//! runs on the macOS versions it supports, not only the build machine's.
//!
//! Only what calls need is built: VP8, real-time, no tools or tests. The
//! result is cached in Cargo's build directory; it's rebuilt when the
//! submodule moves or the target changes.
//!
//! On Windows (MSVC) libvpx's configure writes Visual Studio projects
//! instead of makefiles, as vcpkg's port uses it: configure and `make
//! dist` under bash (Git for Windows' or MSYS2's, with `make` and `nasm`
//! on the PATH), then MSBuild builds `vpxmd.lib` (the C runtime Rust links
//! by default).
//!
//! `HORO_SYSTEM_VPX=1` links the system's libvpx instead (through
//! pkg-config), for a quick local build without compiling libvpx.

use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=HORO_SYSTEM_VPX");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    println!("cargo:rerun-if-env-changed=IPHONEOS_DEPLOYMENT_TARGET");
    if env::var_os("CARGO_FEATURE_MEDIA").is_none() {
        return;
    }
    let target = env::var("TARGET").unwrap();
    if target.contains("apple-darwin") || target.contains("apple-ios") {
        println!("cargo:rustc-link-lib=framework=VideoToolbox");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        println!("cargo:rustc-link-lib=framework=CoreVideo");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
    if env::var_os("HORO_SYSTEM_VPX").is_some_and(|v| v != "0") {
        if let Err(e) = pkg_config::Config::new().atleast_version("1.13").probe("vpx") {
            panic!("HORO_SYSTEM_VPX is set but libvpx wasn't found ({e})");
        }
        return;
    }

    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/libvpx");
    if !source.join("configure").exists() {
        panic!("third_party/libvpx is empty: run `git submodule update --init --depth 1 third_party/libvpx` (or set HORO_SYSTEM_VPX=1)");
    }
    // Rebuild when the submodule moves to another version.
    println!("cargo:rerun-if-changed={}", source.join("CHANGELOG").display());

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("libvpx");
    if target.ends_with("-windows-msvc") {
        let lib_dir = out.join(if target.starts_with("aarch64") { "ARM64" } else { "x64" }).join("Release");
        if !lib_dir.join("vpxmd.lib").exists() {
            build_msvc(&source, &out, &target);
        }
        println!("cargo:rustc-link-search=native={}", lib_dir.display());
        println!("cargo:rustc-link-lib=static=vpxmd");
        return;
    }
    if !out.join("libvpx.a").exists() {
        build(&source, &out, &target);
    }
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=vpx");
}

/// The configure, generate and MSBuild steps for Windows.
fn build_msvc(source: &Path, out: &Path, target: &str) {
    let (vpx_target, platform) = match target {
        "x86_64-pc-windows-msvc" => ("x86_64-win64-vs17", "x64"),
        "aarch64-pc-windows-msvc" => ("arm64-win64-vs17", "ARM64"),
        other => panic!("building libvpx for {other} isn't set up yet; set HORO_SYSTEM_VPX=1 to use an installed one"),
    };
    let _ = std::fs::remove_dir_all(out);
    std::fs::create_dir_all(out).unwrap();

    // bash wants `/c/…` rather than `C:\…`.
    let unix = |path: &Path| {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().replace('\\', "/");
        let path = path.trim_start_matches("//?/");
        match path.split_once(":/") {
            Some((drive, rest)) if drive.len() == 1 => format!("/{}/{rest}", drive.to_lowercase()),
            _ => path.to_owned(),
        }
    };
    let configure = format!(
        "{} --target={vpx_target} --as=nasm --enable-static --disable-shared --enable-vp8 --disable-vp9 --enable-realtime-only \
         --disable-examples --disable-tools --disable-docs --disable-unit-tests --disable-webm-io --disable-libyuv",
        unix(&source.join("configure")),
    );
    let (bash, extra_path) = find_windows_bash();
    let bash_cmd = |script: &str| {
        let mut cmd = Command::new(&bash);
        cmd.current_dir(out).args(["--noprofile", "--norc", "-c", script]);
        if let Some(dir) = &extra_path {
            let mut paths = vec![dir.clone()];
            if let Some(existing) = env::var_os("PATH") {
                paths.extend(env::split_paths(&existing));
            }
            if let Ok(joined) = env::join_paths(paths) {
                cmd.env("PATH", joined);
            }
        }
        cmd
    };
    run(&mut bash_cmd(&configure), "configuring libvpx");
    // Writes vpx.vcxproj and the headers it needs.
    run(&mut bash_cmd("make dist"), "generating libvpx's projects");

    let msbuild = cc::windows_registry::find_tool(target, "msbuild.exe").unwrap_or_else(|| panic!("MSBuild not found: install Visual Studio's C++ build tools"));
    run(
        msbuild
            .to_command()
            .current_dir(out)
            .arg("vpx.vcxproj")
            .args([
                "/m",
                "/nologo",
                "/p:Configuration=Release",
                &format!("/p:Platform={platform}"),
                // vpx.vcxproj enables /GL (WholeProgramOptimization) in Release,
                // which writes MSVC LTCG bitcode instead of COFF objects; rustc
                // can't bundle those symbols into an rlib.
                "/p:WholeProgramOptimization=false",
            ])
            // The project puts its output under $(SolutionDir), which only a
            // solution build sets: it's this directory.
            .arg(format!("/p:SolutionDir={}\\", out.display())),
        "building libvpx",
    );
}

/// Find MSYS2's or Git for Windows' `bash.exe`, skipping WSL's shim in
/// `Windows\System32\bash.exe` (which fails when no WSL distro is installed).
///
/// Prefers MSYS2 when both `bash.exe` and `make.exe` are present there, and
/// returns its `usr\bin` directory to prepend to `PATH` for the configure and
/// `make dist` steps only — MSYS2's `make` understands `/d/…` POSIX paths
/// whereas native Win32 `make` (e.g. Chocolatey's) does not.
fn find_windows_bash() -> (PathBuf, Option<PathBuf>) {
    let msys_bin = PathBuf::from(r"C:\msys64\usr\bin");
    let msys_bash = msys_bin.join("bash.exe");
    if msys_bash.is_file() && msys_bin.join("make.exe").is_file() {
        return (msys_bash, Some(msys_bin));
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            let lower = dir.to_string_lossy().to_ascii_lowercase();
            if lower.contains(r"\windows\system32") || lower.contains(r"\windowsapps") {
                continue;
            }
            let bash = dir.join("bash.exe");
            if bash.is_file() {
                return (bash, None);
            }
        }
    }
    for candidate in [
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        r"C:\msys64\usr\bin\bash.exe",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return (path, None);
        }
    }
    (PathBuf::from("bash"), None)
}

/// libvpx's own name for a Rust target.
fn vpx_target(target: &str) -> &'static str {
    match target {
        "aarch64-apple-darwin" => "arm64-darwin20-gcc",
        "x86_64-apple-darwin" => "x86_64-darwin20-gcc",
        // libvpx has no Apple-silicon simulator target: the device's, with
        // the simulator's SDK and triple swapped in (see `build`).
        "aarch64-apple-ios" | "aarch64-apple-ios-sim" => "arm64-darwin-gcc",
        "x86_64-apple-ios" => "x86_64-iphonesimulator-gcc",
        "aarch64-unknown-linux-gnu" => "arm64-linux-gcc",
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gcc",
        "aarch64-linux-android" => "arm64-android-gcc",
        other => panic!("building libvpx for {other} isn't set up yet; set HORO_SYSTEM_VPX=1 to use an installed one"),
    }
}

fn build(source: &Path, out: &Path, target: &str) {
    let _ = std::fs::remove_dir_all(out);
    std::fs::create_dir_all(out).unwrap();

    let mut cflags = vec!["-O2".to_owned()];
    if target.ends_with("apple-darwin") {
        // What the app supports, not what this Mac runs.
        let min = env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "11.0".into());
        cflags.push(format!("-mmacosx-version-min={min}"));
    }
    // libvpx's configure asks for iOS 7; ask for what the Rust side is built
    // for (rustc's own defaults unless IPHONEOS_DEPLOYMENT_TARGET says), so
    // the linker doesn't warn that the library wants a newer iOS than the app.
    let mut ldflags = Vec::new();
    if target.contains("-apple-ios") {
        let simulator = target.ends_with("-sim") || target.starts_with("x86_64");
        let min = env::var("IPHONEOS_DEPLOYMENT_TARGET").unwrap_or_else(|_| if target == "aarch64-apple-ios-sim" { "14.0" } else { "10.0" }.into());
        if target == "aarch64-apple-ios-sim" {
            // Later flags win: the simulator's triple and SDK over the
            // device's that configure puts first. Its flag checks run with
            // -Werror, so say the override is meant.
            let sdk = xcrun_sdk_path("iphonesimulator");
            let flags = ["-Wno-overriding-option".to_owned(), format!("-target arm64-apple-ios{min}-simulator"), format!("-isysroot {sdk}")];
            cflags.extend(flags.iter().cloned());
            ldflags.extend(flags);
        } else if simulator {
            cflags.push(format!("-mios-simulator-version-min={min}"));
        } else {
            cflags.push(format!("-miphoneos-version-min={min}"));
        }
    }

    let mut configure = Command::new(source.join("configure"));
    configure
        .current_dir(out)
        .arg(format!("--target={}", vpx_target(target)))
        .args([
            "--enable-static",
            "--disable-shared",
            "--enable-pic",
            "--enable-vp8",
            "--disable-vp9",
            "--enable-realtime-only",
            "--disable-examples",
            "--disable-tools",
            "--disable-docs",
            "--disable-unit-tests",
            "--disable-webm-io",
            "--disable-libyuv",
            "--disable-install-bins",
            "--disable-install-srcs",
        ])
        .arg(format!("--extra-cflags={}", cflags.join(" ")));
    if target.starts_with("x86_64") {
        configure.arg("--as=nasm");
    }
    if !ldflags.is_empty() {
        // configure's link checks; the library itself is only archived.
        configure.env("LDFLAGS", ldflags.join(" "));
    }
    if target.contains("-android") {
        // configure would take the host's gcc: use the NDK's clang and
        // llvm-ar, as cc finds them (cargo-ndk sets them up per target).
        // Its flags carry the target and API level (`--target=aarch64-linux-android26`).
        let cc = cc::Build::new().get_compiler();
        let ar = cc::Build::new().get_archiver();
        let tool_dir = cc.path().parent().map(Path::to_path_buf).unwrap_or_default();
        let target_flags: Vec<String> =
            cc.args().iter().map(|a| a.to_string_lossy().into_owned()).filter(|a| a.starts_with("--target")).collect();
        let with_flags = |tool: &Path| format!("{} {}", tool.display(), target_flags.join(" "));
        let cxx = cc.path().with_file_name(format!("{}++", cc.path().file_name().unwrap().to_string_lossy()));
        configure
            .env("CC", with_flags(cc.path()))
            .env("CXX", with_flags(&cxx))
            .env("LD", with_flags(cc.path()))
            .env("AS", with_flags(cc.path()))
            .env("AR", ar.get_program())
            .env("NM", tool_dir.join("llvm-nm"))
            .env("STRIP", tool_dir.join("llvm-strip"));
    }
    run(&mut configure, "configuring libvpx");

    let jobs = env::var("NUM_JOBS").unwrap_or_else(|_| "4".into());
    run(Command::new("make").current_dir(out).arg(format!("-j{jobs}")).arg("libvpx.a"), "building libvpx");
}

/// The path of an Xcode SDK (`iphoneos`, `iphonesimulator`).
fn xcrun_sdk_path(sdk: &str) -> String {
    let output = Command::new("xcrun").args(["--sdk", sdk, "--show-sdk-path"]).output().unwrap_or_else(|e| panic!("finding the {sdk} SDK: {e}"));
    if !output.status.success() {
        panic!("finding the {sdk} SDK failed (is Xcode installed?):\n{}", String::from_utf8_lossy(&output.stderr));
    }
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn run(command: &mut Command, what: &str) {
    let output = command.output().unwrap_or_else(|e| panic!("{what}: {e}"));
    if !output.status.success() {
        panic!("{what} failed:\n{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    }
}
