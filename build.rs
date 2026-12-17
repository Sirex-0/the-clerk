//! Link the supplied Clerk mark into the Windows Explorer/Start menu icon.
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/the-clerk.png");
    println!("cargo:rerun-if-changed=assets/the-clerk-win.res");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var_os("CARGO_FEATURE_DESKTOP").is_none()
    {
        return;
    }

    // Microsoft LINK and the project's MinGW rust-lld accept a raw .res.
    // Ordinary GNU BFD linkers need windres conversion, so don't break those
    // optional builds: they still get the app window's copy of the logo.
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let flags = env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    if target_env != "msvc" && !flags.contains("linker-flavor=ld.lld") {
        println!("cargo:warning=Skipping the Explorer icon on this Windows linker");
        return;
    }

    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest directory"));
    let source = fs::read(root.join("assets/the-clerk.png")).expect("Clerk icon PNG");
    let resource = root.join("assets/the-clerk-win.res");
    let native = fs::read(&resource).expect("Clerk icon resource");
    assert!(
        !source.is_empty() && native.windows(source.len()).any(|bytes| bytes == source),
        "Refresh the Windows icon with python packaging/generate-windows-icon.py"
    );
    println!(
        "cargo:rustc-link-arg-bin=the-clerk-gui={}",
        resource.display()
    );
    if env::var_os("CARGO_FEATURE_WINDOWS_SETUP").is_some() {
        println!(
            "cargo:rustc-link-arg-bin=the-clerk-setup={}",
            resource.display()
        );
    }
}
