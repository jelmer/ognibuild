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
