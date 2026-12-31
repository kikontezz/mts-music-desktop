//! Embeds the application icon and version resource into the Windows binary.
//!
//! Uses `windres` for the GNU toolchain and `rc.exe` for MSVC so the same
//! `cargo build` works locally (MinGW) and on GitHub's `windows-latest` (MSVC).

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let res = out_dir.join("app.res");
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let status = if target_env == "msvc" {
        Command::new("rc.exe")
            .args(["/nologo", "/fo"])
            .arg(&res)
            .arg("assets/app.rc")
            .status()
    } else {
        Command::new("windres")
            .arg("assets/app.rc")
            .arg("-O")
            .arg("coff")
            .arg("-o")
            .arg(&res)
            .status()
    };

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bins={}", res.display());
        }
        Ok(s) => {
            println!("cargo:warning=resource compiler failed with {s}; building without icon/version resource");
        }
        Err(err) => {
            println!("cargo:warning=cannot run resource compiler ({err}); building without icon/version resource");
        }
    }
}
