//! The screenshots' tool makes the same pictures each time it runs on one
//! machine: what the window animates stands still at the same place,
//! so a picture changes only when the window does. Two machines' fonts
//! and icon themes differ, so this compares two runs, not the pictures
//! in the repository.

use std::path::Path;
use std::process::Command;

/// Run the tool into `out`, and read back each picture it wrote, by name.
fn pictures(out: &Path) -> Vec<(String, Vec<u8>)> {
    let status = Command::new(env!("CARGO_BIN_EXE_tisvlay-screenshots"))
        .arg(out)
        .status()
        .expect("the tool starts, as the test target builds it");
    assert!(status.success(), "the tool failed: {status}");
    let mut pictures: Vec<_> = std::fs::read_dir(out)
        .expect("the tool's directory reads, as the test made it")
        .map(|entry| {
            let path = entry
                .expect("an entry reads, as the test made the directory")
                .path();
            let name = path
                .file_name()
                .expect("an entry has a name, being in a directory")
                .to_string_lossy()
                .into_owned();
            let bytes = std::fs::read(&path).expect("a picture reads, as the tool wrote it");
            (name, bytes)
        })
        .collect();
    pictures.sort();
    pictures
}

#[test]
fn two_runs_make_the_same_pictures() {
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = (pictures(first.path()), pictures(second.path()));
    assert!(!first.is_empty(), "the tool wrote no pictures");
    let names = |pictures: &[(String, Vec<u8>)]| -> Vec<String> {
        pictures.iter().map(|(name, _)| name.clone()).collect()
    };
    assert_eq!(names(&first), names(&second));
    let differ: Vec<&str> = first
        .iter()
        .zip(&second)
        .filter(|((_, a), (_, b))| a != b)
        .map(|((name, _), _)| name.as_str())
        .collect();
    assert!(
        differ.is_empty(),
        "drawn differently by two runs: {differ:?}"
    );
}
