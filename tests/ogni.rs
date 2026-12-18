#![cfg(feature = "cli")]

use std::process::Command;

#[test]
fn test_copy_out_relative_to_start_directory() {
    let start = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ogni"))
        .current_dir(start.path())
        .arg("-d")
        .arg(project.path())
        .args(["exec", "--copy-out", "made:copied", "--", "touch", "made"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(start.path().join("copied").exists());
    assert!(!project.path().join("copied").exists());
}

#[cfg(unix)]
#[test]
fn test_build_without_which() {
    // In the global scope, ogni looks for apt-get and dnf, and the node build
    // system checks that npm is present.
    let bin = tempfile::tempdir().unwrap();
    for name in ["sh", "npm"] {
        std::os::unix::fs::symlink("/bin/sh", bin.path().join(name)).unwrap();
    }
    let project = tempfile::tempdir().unwrap();
    std::fs::write(project.path().join("package.json"), r#"{"name": "x"}"#).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ogni"))
        .env("PATH", bin.path())
        .arg("-d")
        .arg(project.path())
        .args(["--installation-scope", "global", "build"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
