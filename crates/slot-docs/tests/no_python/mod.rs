//! The repositories of Entaxis hold no Python: no file with the name of one, and none whose
//! first line starts a Python interpreter.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Command;

/// The names of the files that are Python, by the end of the name or by the first line.
fn python(files: &[(String, String)]) -> Vec<&str> {
    files
        .iter()
        .filter(|(name, first)| {
            [".py", ".pyw", ".pyi"]
                .iter()
                .any(|end| name.ends_with(end))
                || (first.starts_with("#!") && first.contains("python"))
        })
        .map(|(name, _)| name.as_str())
        .collect()
}

/// The first line of a file, at most 256 octets of it. A link, a submodule and a file that is
/// deleted in the checkout have none.
fn first_line(path: &Path) -> String {
    if !path.symlink_metadata().is_ok_and(|about| about.is_file()) {
        return String::new();
    }
    let file = File::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let mut line = Vec::new();
    BufReader::new(file.take(256))
        .read_until(b'\n', &mut line)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    String::from_utf8_lossy(&line).into_owned()
}

/// Every file git tracks below `root`, with its first line. A copy without its git repository
/// fails here: nobody can say which files it tracks.
fn tracked(root: &Path) -> Vec<(String, String)> {
    let git = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .expect("run git");
    assert!(
        git.status.success(),
        "this test reads the files git tracks and needs the git repository of {}: {}",
        root.display(),
        String::from_utf8_lossy(&git.stderr)
    );
    let files: Vec<_> = String::from_utf8_lossy(&git.stdout)
        .split_terminator('\0')
        .map(|name| (name.to_owned(), first_line(&root.join(name))))
        .collect();
    assert!(
        files.iter().any(|(name, _)| name == "Cargo.toml"),
        "git does not track Cargo.toml of {}: this is a copy without its own git repository",
        root.display()
    );
    files
}

#[test]
fn the_repository_holds_no_python() {
    let files = tracked(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let found = python(&files);
    assert!(
        found.is_empty(),
        "the repositories of Entaxis hold no Python: {}",
        found.join(", ")
    );
}

#[test]
fn a_python_file_is_found_by_its_name_or_its_first_line() {
    let files = [
        ("tools/report.py", "import sys\n"),
        ("tools/window.pyw", ""),
        ("tools/types.pyi", ""),
        ("tools/report", "#!/usr/bin/env python3\n"),
        ("tools/report.sh", "#!/bin/sh\n"),
        ("docs/python.md", "# How python is counted\n"),
    ]
    .map(|(name, first)| (name.to_owned(), first.to_owned()));
    assert_eq!(
        python(&files),
        [
            "tools/report.py",
            "tools/window.pyw",
            "tools/types.pyi",
            "tools/report"
        ]
    );
}
