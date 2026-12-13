// Builds the Go protocol core (../core) as a C static library and links it.
use std::{env, path::PathBuf, process::Command};

fn main() {
    slint_build::compile_with_config(
        "ui/app.slint",
        slint_build::CompilerConfiguration::new().with_style("fluent-dark".into()),
    )
    .expect("compiling the Slint UI failed");

    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let core = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap()).join("../core");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();

    let goos = match target_os.as_str() { "macos" => "darwin", o => o };
    let goarch = match target_arch.as_str() { "x86_64" => "amd64", "aarch64" => "arm64", a => a };

    println!("cargo:rerun-if-env-changed=COURIER_SKIP_CORE");
    if env::var_os("COURIER_SKIP_CORE").is_some() {
        return; // type-check only (cargo check for another OS); the binary will not link
    }

    let mut cmd = Command::new(env::var("GO").unwrap_or_else(|_| "go".into()));
    cmd.current_dir(&core)
        .args(["build", "-trimpath", "-ldflags=-s -w", "-buildmode=c-archive", "-o"])
        .arg(out.join("libcourier_core.a"))
        .arg(".")
        .env("CGO_ENABLED", "1")
        .env("GOOS", goos)
        .env("GOARCH", goarch);
    // Cross builds: let the caller pick the C compiler Go should use (e.g. zig cc, mingw).
    if let Ok(cc) = env::var("COURIER_GO_CC") { cmd.env("CC", cc); }
    let status = cmd.status().expect("failed to run `go` (is Go 1.26+ installed?)");
    assert!(status.success(), "building the Go core failed");

    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=courier_core");
    match target_os.as_str() {
        "macos" => {
            for fw in ["CoreFoundation", "Security", "SystemConfiguration"] {
                println!("cargo:rustc-link-lib=framework={fw}");
            }
            println!("cargo:rustc-link-lib=resolv");
        }
        "windows" => {
            for lib in ["ws2_32", "winmm", "ntdll", "userenv", "bcrypt", "advapi32"] {
                println!("cargo:rustc-link-lib={lib}");
            }
        }
        _ => {
            println!("cargo:rustc-link-lib=pthread");
            println!("cargo:rustc-link-lib=dl");
            println!("cargo:rustc-link-lib=m");
        }
    }
    println!("cargo:rerun-if-changed=../core");
    println!("cargo:rerun-if-changed=ui");
}
