//! Builds the UI for the browser: the directory of static files that
//! qarax-server serves at `/ui` (its `ui_dir`).
//!
//!     cargo run --release -p qarax-ui-web -- <output dir>

use anyhow::{Context as _, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};
use wasm_bindgen_cli_support::Bindgen;

const TARGET: &str = "wasm32-unknown-unknown";

fn main() -> Result<()> {
    let out: PathBuf = env::args_os()
        .nth(1)
        .context("usage: qarax-ui-web <output dir>")?
        .into();
    let wasm = build()?;
    fs::create_dir_all(&out)?;
    Bindgen::new()
        .input_path(&wasm)
        .web(true)?
        .typescript(false)
        // The script finds the WebAssembly next to it.
        .omit_default_module_path(false)
        // Every function's name, for stack traces: two fifths of the file.
        .remove_name_section(true)
        .generate(&out)?;
    fs::write(out.join("index.html"), include_str!("../index.html"))?;
    for name in ["index.html", "qarax-ui.js", "qarax-ui_bg.wasm"] {
        compress(&out.join(name))?;
    }
    Ok(())
}

/// Builds the UI's WebAssembly, and returns where it is.
fn build() -> Result<PathBuf> {
    let status = cargo("build")
        .args(["--locked", "--package", "qarax-ui", "--bin", "qarax-ui"])
        .args(["--release", "--target", TARGET])
        .status()?;
    ensure!(status.success(), "the UI didn't build for {TARGET}");

    let metadata = cargo("metadata")
        .args(["--locked", "--no-deps", "--format-version", "1"])
        .output()?;
    ensure!(metadata.status.success(), "cargo metadata failed");
    let metadata: serde_json::Value = serde_json::from_slice(&metadata.stdout)?;
    let target = metadata["target_directory"]
        .as_str()
        .context("cargo metadata names no target directory")?;
    Ok(Path::new(target)
        .join(TARGET)
        .join("release")
        .join("qarax-ui.wasm"))
}

/// Cargo, in the UI's workspace.
fn cargo(command: &str) -> Command {
    let mut cargo = Command::new("cargo");
    cargo
        .arg(command)
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
    cargo
}

/// Writes `<file>.gz` next to a file, which qarax-server sends to browsers
/// that take it: nearly all do, and it's less than a third of the size.
fn compress(path: &Path) -> Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(".gz");
    let mut gz = GzEncoder::new(fs::File::create(name)?, Compression::best());
    std::io::copy(&mut fs::File::open(path)?, &mut gz)?;
    gz.finish()?;
    Ok(())
}
