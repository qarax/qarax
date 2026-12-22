//! `qarax configure` saves in the XDG config directory on every platform. The
//! desktop app reads the file from there, so the two have to agree.

use std::{path::Path, process::Command};

fn configure(home: &Path, xdg_config_home: Option<&Path>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_qarax"));
    command
        .args(["configure", "--server", "http://qarax.example:8000"])
        .args(["--token", "secret"])
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME");
    if let Some(dir) = xdg_config_home {
        command.env("XDG_CONFIG_HOME", dir);
    }
    let out = command.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn configure_saves_in_the_xdg_config_directory() {
    let home = tempfile::tempdir().unwrap();
    configure(home.path(), None);
    assert!(home.path().join(".config/qarax/config.toml").is_file());

    let xdg = tempfile::tempdir().unwrap();
    configure(home.path(), Some(xdg.path()));
    assert!(xdg.path().join("qarax/config.toml").is_file());
}
