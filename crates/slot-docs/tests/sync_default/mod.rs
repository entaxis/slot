//! The sync mode of a node job: the default the node wrapper sets is the one
//! the design names. The environment reference says it too, but is not read
//! here: a docs page that `cargo test` reads must count as code for the pull
//! request scope (`ci::attacks`).

use std::path::{Path, PathBuf};

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo().join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// The value `contrib/slot-wrapper` gives `SLOT_SYNC_IGNORED` when the
/// caller set none (`SLOT_SYNC_IGNORED=${SLOT_SYNC_IGNORED:-<value>}`).
fn wrapper_default() -> String {
    let w = read("contrib/slot-wrapper");
    let line = w
        .lines()
        .find(|l| {
            l.trim_start()
                .starts_with("SLOT_SYNC_IGNORED=${SLOT_SYNC_IGNORED:-")
        })
        .expect("contrib/slot-wrapper sets no default for SLOT_SYNC_IGNORED");
    line.trim()
        .trim_start_matches("SLOT_SYNC_IGNORED=${SLOT_SYNC_IGNORED:-")
        .trim_end_matches('}')
        .to_string()
}

/// The text of the `- Sync:` item of `docs/design.md` § 3.1, joined.
fn design_sync_item() -> String {
    let d = read("docs/design.md");
    let mut item = Vec::new();
    for l in d.lines().skip_while(|l| !l.starts_with("- Sync:")) {
        if !item.is_empty() && (l.starts_with("- ") || l.is_empty()) {
            break;
        }
        item.push(l.trim());
    }
    assert!(!item.is_empty(), "docs/design.md has no `- Sync:` item");
    item.join(" ")
}

#[test]
fn the_design_names_the_sync_default_of_the_node_wrapper() {
    let want = format!("`SLOT_SYNC_IGNORED={}`", wrapper_default());
    let item = design_sync_item();
    assert!(
        item.contains("contrib/slot-wrapper") && item.contains(&want),
        "docs/design.md § 3.1 Sync must say that contrib/slot-wrapper sets {want}: {item}"
    );
}
