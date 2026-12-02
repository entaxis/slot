//! Commands that only delete build output: `cargo clean` and `go clean`.
//! They compile nothing, so `slot <command>` runs them here, outside the
//! pool and never on a build node: a node would clean its own copy and
//! leave this machine's target directory, the one that fills its disk.

/// Whether `argv` only deletes build output: `cargo clean` or `go clean`,
/// named by name or by path, with any flags.
pub fn deletes_output_only(argv: &[String]) -> bool {
    let Some((prog, args)) = argv.split_first() else {
        return false;
    };
    let name = std::path::Path::new(prog)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.as_str() {
        "cargo" => crate::hook::cargo_sub(args) == Some("clean"),
        "go" => {
            args.iter()
                .find(|a| !a.starts_with('-'))
                .map(String::as_str)
                == Some("clean")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn cargo_clean_and_go_clean_only_delete_output() {
        for yes in [
            "cargo clean",
            "cargo clean -p foo --release",
            "cargo +nightly --locked clean",
            "cargo --manifest-path a/Cargo.toml clean",
            "/usr/bin/cargo clean",
            "go clean -cache",
        ] {
            assert!(deletes_output_only(&argv(yes)), "{yes}");
        }
        for no in [
            "cargo build",
            "cargo test clean",
            "cargo --manifest-path clean build",
            "cargo",
            "go build ./clean",
            "make clean",
            "sh -c cargo clean",
        ] {
            assert!(!deletes_output_only(&argv(no)), "{no}");
        }
        assert!(!deletes_output_only(&[]));
    }
}
