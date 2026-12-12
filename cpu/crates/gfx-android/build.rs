//! Link `libnativewindow` for Android builds.
//!
//! `ANativeWindow_*` (see `src/ffi.rs`) live in `libnativewindow.so`,
//! whose NDK stub library only exists in the API 26+ sysroot
//! directories. cargo-ndk builds against its default API 21 sysroot,
//! where `-lnativewindow` cannot be found (`ld.lld: unable to find
//! library -lnativewindow`, CI 2026-12-12). Add the API 26 stub
//! directory of whatever NDK is configured to the link search path
//! so the direct `#[link(name = "nativewindow")]` resolves; the
//! resulting DT_NEEDED loads the system library at runtime on every
//! API 26+ device (the app's minSdk is 26).

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_NDK_SYSROOT_PATH");
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_HOME");
    println!("cargo:rerun-if-env-changed=ANDROID_NDK_ROOT");
    println!("cargo:rerun-if-env-changed=NDK_HOME");
    println!("cargo:rerun-if-changed=build.rs");

    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("android") {
        return;
    }
    println!("cargo:rustc-link-lib=nativewindow");

    // Stub directory name per target ABI (the app ships arm64 only,
    // but the crate should not break x86_64 emulator builds).
    let abi_dir = if target.contains("aarch64") {
        "aarch64-linux-android"
    } else if target.contains("x86_64") {
        "x86_64-linux-android"
    } else if target.contains("armv7") || target.starts_with("arm") {
        "arm-linux-androideabi"
    } else {
        return;
    };

    // cargo-ndk exports the sysroot it resolved (CARGO_NDK_SYSROOT_PATH)
    // but not ANDROID_NDK_HOME; probe it first, then the usual vars.
    if let Ok(sysroot) = std::env::var("CARGO_NDK_SYSROOT_PATH") {
        let stub_dir = std::path::Path::new(&sysroot).join(format!("usr/lib/{abi_dir}/26"));
        if stub_dir.join("libnativewindow.so").is_file() {
            println!("cargo:rustc-link-search=native={}", stub_dir.display());
            return;
        }
    }

    let ndk = std::env::var("ANDROID_NDK_HOME")
        .or_else(|_| std::env::var("ANDROID_NDK_ROOT"))
        .or_else(|_| std::env::var("NDK_HOME"));
    let Ok(ndk) = ndk else { return };
    let prebuilt = std::path::Path::new(&ndk).join("toolchains/llvm/prebuilt");
    let Ok(hosts) = std::fs::read_dir(&prebuilt) else { return };
    for host in hosts.flatten() {
        let stub_dir = host.path().join(format!("sysroot/usr/lib/{abi_dir}/26"));
        if stub_dir.join("libnativewindow.so").is_file() {
            println!("cargo:rustc-link-search=native={}", stub_dir.display());
            return;
        }
    }
}
