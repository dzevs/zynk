use std::{env, error::Error, path::PathBuf, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=native/proc_facts.c");
    println!("cargo:rerun-if-changed=migrations/zynk");
    println!("cargo:rerun-if-env-changed=SDKROOT");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    if env::var("CARGO_CFG_TARGET_OS")? != "macos" {
        return Ok(());
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    let sdk = env::var_os("SDKROOT").ok_or("native SDKROOT is required")?;
    let deployment = env::var("MACOSX_DEPLOYMENT_TARGET")?;
    if deployment != "15.0" {
        return Err("native process facts require deployment target 15.0".into());
    }
    let object = out.join("proc_facts.o");
    let status = Command::new("/usr/bin/clang")
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-isysroot"])
        .arg(sdk)
        .arg(format!("-mmacosx-version-min={deployment}"))
        .args(["-c", "native/proc_facts.c", "-o"])
        .arg(&object)
        .status()?;
    if !status.success() {
        return Err("native facts compilation failed".into());
    }
    let status = Command::new("/usr/bin/ar")
        .arg("crs")
        .arg(out.join("libzynk_native.a"))
        .arg(object)
        .status()?;
    if !status.success() {
        return Err("native facts archive failed".into());
    }
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=zynk_native");
    Ok(())
}
