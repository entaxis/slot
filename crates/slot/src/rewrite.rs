//! Replaces server paths with client paths in streamed output, line by
//! line, so a path is never split across chunks: the server workspace path
//! with the client path, and for a job in a tree view
//! (`slot serve --tree-view`) the view's paths with the real ones.

/// Line-buffered path rewriter.
#[derive(Debug, Default)]
pub struct Rewriter {
    /// `(from, to)` pairs with a non-empty `from`; at each position the
    /// first pair whose `from` starts there wins.
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    buf: Vec<u8>,
}

const MAX_LINE: usize = 64 << 10;

impl Rewriter {
    /// A rewriter that passes bytes through unchanged when `from` is empty.
    pub fn new(from: &str, to: &str) -> Self {
        Self::pairs(&[(from.to_string(), to.to_string())])
    }

    /// A rewriter of several `(from, to)` pairs; a pair with an empty
    /// `from` is left out, and with none left bytes pass through unchanged.
    pub fn pairs(pairs: &[(String, String)]) -> Self {
        Self {
            pairs: pairs
                .iter()
                .filter(|(f, _)| !f.is_empty())
                .map(|(f, t)| (f.as_bytes().to_vec(), t.as_bytes().to_vec()))
                .collect(),
            buf: Vec::new(),
        }
    }

    /// Feeds bytes; returns what can be emitted now.
    pub fn push(&mut self, p: &[u8]) -> Vec<u8> {
        if self.pairs.is_empty() {
            return p.to_vec();
        }
        self.buf.extend_from_slice(p);
        let cut = match self.buf.iter().rposition(|&b| b == b'\n') {
            Some(i) => i + 1,
            None if self.buf.len() >= MAX_LINE => self.buf.len(),
            None => return Vec::new(),
        };
        let rest = self.buf.split_off(cut);
        let out = replace(&self.buf, &self.pairs);
        self.buf = rest;
        out
    }

    /// Flushes a trailing partial line.
    pub fn finish(&mut self) -> Vec<u8> {
        let out = replace(&self.buf, &self.pairs);
        self.buf.clear();
        out
    }
}

fn replace(hay: &[u8], pairs: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    if pairs.is_empty() {
        return hay.to_vec();
    }
    let mut out = Vec::with_capacity(hay.len());
    let mut i = 0;
    while i < hay.len() {
        if let Some((from, to)) = pairs.iter().find(|(f, _)| hay[i..].starts_with(f)) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(hay[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_split_across_writes() {
        let mut r = Rewriter::new("/srv/ws/abc", "/client/repo");
        let mut out = Vec::new();
        for p in [
            "error at /srv/w",
            "s/abc/src/lib.rs:3\nnext /srv/ws/",
            "abc/x",
        ] {
            out.extend(r.push(p.as_bytes()));
        }
        out.extend(r.finish());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "error at /client/repo/src/lib.rs:3\nnext /client/repo/x"
        );
    }

    /// A tree view's two paths and the workspace path, each back to its
    /// own place, in one line and across writes.
    #[test]
    fn several_pairs_each_go_back_to_their_own_path() {
        let mut r = Rewriter::pairs(&[
            ("/v/src/r".into(), "/client/r".into()),
            ("/v/target/r".into(), "/n/cache/target/abc".into()),
            (String::new(), "/never".into()),
        ]);
        let mut out = r.push(b"error at /v/src/r/src/lib.rs:3 (/v/tar");
        out.extend(r.push(b"get/r/debug/x)\n"));
        out.extend(r.finish());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "error at /client/r/src/lib.rs:3 (/n/cache/target/abc/debug/x)\n"
        );
    }

    #[test]
    fn empty_from_passes_through() {
        let mut r = Rewriter::new("", "");
        assert_eq!(r.push(b"partial"), b"partial");
    }
}
