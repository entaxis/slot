//! The output of a check: the files in `orders-1/output` of the state
//! directory.
//!
//! What the command of a check says on its standard output and its standard
//! error is text of the commit's own code. The daemon keeps the end of it,
//! at most as many octets as the settings name, in one file per id of an
//! order, for its owner alone. Of that text it says nothing: an answer
//! names the file, its length, its SHA-256 and how many octets the limit
//! left out, and no line of the daemon has a part of it.
//!
//! The file is written once, when the check ended, beside the copies of the
//! commits and in none of them. Its length and its SHA-256 are saved with
//! the first answer of the id. A file that is not the saved one any more is
//! gone: the output cannot be made again, and nothing writes the file a
//! second time.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The name of the folder in `orders-1` of the state directory.
pub const DIR: &str = "output";

/// What is saved of the file of one output, with the first answer of its
/// id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    /// The length of the file in octets.
    pub length: u64,
    /// Its SHA-256, 64 of `0-9a-f`.
    pub sha256: String,
    /// The octets of the output that the limit left out of the file.
    pub left_out: u64,
}

/// The end of an output: its last octets up to a limit, and the count of
/// all it had.
#[derive(Debug)]
pub struct Tail {
    limit: usize,
    /// The octets the output had.
    all: u64,
    kept: VecDeque<u8>,
}

impl Tail {
    /// The end of an output of which at most `limit` octets are kept.
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            all: 0,
            kept: VecDeque::new(),
        }
    }

    /// Takes the next octets of the output.
    pub fn push(&mut self, octets: &[u8]) {
        self.all += octets.len() as u64;
        // Of these, the last `limit` alone can stay.
        let octets = &octets[octets.len().saturating_sub(self.limit)..];
        let over = (self.kept.len() + octets.len()).saturating_sub(self.limit);
        self.kept.drain(..over);
        self.kept.extend(octets);
    }

    /// The output had `all` octets, of which this end got the last ones: so
    /// says who kept the end of an output and counted the rest.
    pub fn counted(&mut self, all: u64) {
        self.all = self.all.max(all);
    }

    /// The octets of the file, and how many of the output the limit left
    /// out. An output that was cut starts at a character: the octets of a
    /// UTF-8 character the cut went through are left out with its start.
    fn cut(self) -> (Vec<u8>, u64) {
        let mut octets: Vec<u8> = self.kept.into();
        if self.all > octets.len() as u64 {
            let first = octets.iter().take(3);
            let rest = first.take_while(|b| (**b & 0xC0) == 0x80).count();
            octets.drain(..rest);
        }
        let left_out = self.all - octets.len() as u64;
        (octets, left_out)
    }
}

/// The SHA-256 of `octets`, 64 of `0-9a-f`.
pub fn sha256(octets: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(octets)
        .iter()
        .fold(String::new(), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
}

/// Writes the end `tail` of the output of the order `id` to its file in
/// the folder `dir`, for its owner alone, and returns what is saved of it.
/// The octets are written under another name and synced, then the file
/// gets its name: a file with the name of an id is a whole one.
pub fn write(dir: &Path, id: &str, tail: Tail) -> io::Result<Kept> {
    let (octets, left_out) = tail.cut();
    let (path, part) = (dir.join(id), dir.join(format!("{id}.part")));
    let mut made = OpenOptions::new();
    made.write(true).create(true).truncate(true).mode(0o600);
    let mut file = made.custom_flags(nix::libc::O_NOFOLLOW).open(&part)?;
    // A file of that name that was there has its own rights.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(&octets)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&part, &path)?;
    File::open(dir)?.sync_all()?;
    Ok(Kept {
        length: octets.len() as u64,
        sha256: sha256(&octets),
        left_out,
    })
}

/// Whether the file of the order `id` in the folder `dir` is the one that
/// `kept` was saved of: a regular file of that length with that SHA-256. A
/// link is not followed, and no more than that length is read.
pub fn is_kept(dir: &Path, id: &str, kept: &Kept) -> bool {
    let mut open = OpenOptions::new();
    let flags = nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK;
    let Ok(file) = open.read(true).custom_flags(flags).open(dir.join(id)) else {
        return false;
    };
    let whole = file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() == kept.length);
    if !whole {
        return false;
    }
    // One octet more is the sign of a file that grew meanwhile.
    let mut octets = Vec::new();
    let read = file.take(kept.length + 1).read_to_end(&mut octets);
    read.is_ok() && octets.len() as u64 == kept.length && sha256(&octets) == kept.sha256
}

/// Removes the file of the order `id` in the folder `dir`. No file of
/// that name is no error.
pub fn remove(dir: &Path, id: &str) -> io::Result<()> {
    match std::fs::remove_file(dir.join(id)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SHA-256 of the three octets `abc`, as FIPS 180-2 gives it.
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn tail(limit: usize, parts: &[&str]) -> Tail {
        let mut tail = Tail::new(limit);
        for part in parts {
            tail.push(part.as_bytes());
        }
        tail
    }

    #[test]
    fn an_output_within_the_limit_is_kept_whole() {
        let (octets, left_out) = tail(6, &["ab", "", "cdef"]).cut();
        assert_eq!((octets.as_slice(), left_out), (&b"abcdef"[..], 0));
        let (octets, left_out) = tail(6, &[]).cut();
        assert_eq!((octets.len(), left_out), (0, 0));
    }

    #[test]
    fn an_output_over_the_limit_keeps_its_end_and_counts_the_rest() {
        // Over the limit by parts, and by one part alone.
        let (octets, left_out) = tail(4, &["ab", "cd", "ef", "g"]).cut();
        assert_eq!((octets.as_slice(), left_out), (&b"defg"[..], 3));
        let (octets, left_out) = tail(4, &["x", "abcdefg"]).cut();
        assert_eq!((octets.as_slice(), left_out), (&b"defg"[..], 4));
        // Who kept the end and counted the rest says the count.
        let mut end = tail(4, &["efg"]);
        end.counted(7);
        end.counted(2);
        let (octets, left_out) = end.cut();
        assert_eq!((octets.as_slice(), left_out), (&b"efg"[..], 4));
    }

    #[test]
    fn a_cut_through_a_character_leaves_the_rest_of_it_out() {
        // `é` is two octets and `€` three: the cut goes through each.
        let (octets, left_out) = tail(3, &["aé", "bc"]).cut();
        assert_eq!((octets.as_slice(), left_out), (&b"bc"[..], 3));
        let (octets, left_out) = tail(4, &["€", "xy"]).cut();
        assert_eq!((octets.as_slice(), left_out), (&b"xy"[..], 3));
        // A cut before a character keeps it, and so does an output that
        // was not cut.
        let (octets, left_out) = tail(3, &["ab", "éc"]).cut();
        assert_eq!((octets.as_slice(), left_out), ("éc".as_bytes(), 2));
        let (octets, left_out) = tail(8, &["é"]).cut();
        assert_eq!((octets.as_slice(), left_out), ("é".as_bytes(), 0));
    }

    #[test]
    fn the_file_of_an_output_is_its_owners_alone_and_is_known_by_its_octets() {
        let d = tempfile::tempdir().unwrap();
        let kept = write(d.path(), "o-1", tail(8, &["abc"])).unwrap();
        let want = Kept {
            length: 3,
            sha256: ABC.to_string(),
            left_out: 0,
        };
        assert_eq!(kept, want);
        let path = d.path().join("o-1");
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600);
        assert!(!d.path().join("o-1.part").exists());
        assert!(is_kept(d.path(), "o-1", &kept));
        // Other octets of that length, more octets, and none.
        for other in ["abd", "abcd", ""] {
            std::fs::write(&path, other).unwrap();
            assert!(!is_kept(d.path(), "o-1", &kept), "{other:?}");
        }
        // The octets again, in a file that others may read by now.
        std::fs::write(&path, "abc").unwrap();
        assert!(is_kept(d.path(), "o-1", &kept));
        // A link to such a file is not the file, and no file is none.
        std::os::unix::fs::symlink(&path, d.path().join("o-2")).unwrap();
        assert!(!is_kept(d.path(), "o-2", &kept));
        remove(d.path(), "o-1").unwrap();
        assert!(!is_kept(d.path(), "o-1", &kept));
        remove(d.path(), "o-1").unwrap();
    }

    #[test]
    fn a_file_under_the_other_name_that_was_there_is_written_over_with_its_rights() {
        let d = tempfile::tempdir().unwrap();
        let part = d.path().join("o-1.part");
        std::fs::write(&part, "what a write that was killed left").unwrap();
        std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o644)).unwrap();
        let kept = write(d.path(), "o-1", tail(2, &["abc"])).unwrap();
        assert_eq!((kept.length, kept.left_out), (2, 1));
        let path = d.path().join("o-1");
        assert_eq!(std::fs::read(&path).unwrap(), b"bc");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600);
        // A link under that name is not written through.
        let aside = d.path().join("aside");
        std::fs::write(&aside, "kept").unwrap();
        std::os::unix::fs::symlink(&aside, d.path().join("o-2.part")).unwrap();
        assert!(write(d.path(), "o-2", tail(2, &["abc"])).is_err());
        assert_eq!(std::fs::read(&aside).unwrap(), b"kept");
    }
}
