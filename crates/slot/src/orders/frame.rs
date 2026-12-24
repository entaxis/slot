//! The lines of an order and of its answer (`orders/1`).
//!
//! An order is one JSON object on one line: `version` (the number 1),
//! `order` (`check`, `look` or `show`), `id` (1 to 64 of `a-z0-9-`, not
//! starting with `-`) and the fields of that order. The order `check` has
//! `tree` and `name` in the form of an id and `commit`, 40 or 64 of
//! `0-9a-f`; the orders `look` and `show` have none. A line with an
//! unknown, a missing or a repeated field is refused.
//!
//! An answer is one JSON object on one line, written without a space and
//! with its fields in one order: `version`, `service`, `ok`, `order` and
//! `id` (each absent when the line held no readable one), then `state` and
//! the fields of that state, or `refusal` and nothing else. An answer
//! carries no free text: every string in it is a name of this module or a
//! value the order had, in a form checked here. The one string beside
//! those is the `path` of a shown output, which the daemon makes from its
//! state directory and the id.

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::Value;

/// The version of the frame.
pub const VERSION: i64 = 1;

/// The name of this service, in every answer.
pub const SERVICE: &str = "slot";

/// The longest line of an order in octets, with its line feed.
pub const MAX_LINE: usize = 4096;

/// The order of a check.
pub const CHECK: &str = "check";

/// The order that asks what became of an id.
pub const LOOK: &str = "look";

/// The order that asks for the file with the output of an ended check.
pub const SHOW: &str = "show";

/// The state of the answer that names such a file.
pub const SHOWN: &str = "shown";

/// Refusal: the line is no order: not one JSON object, a field unknown,
/// missing, repeated or of another type, or more than [`MAX_LINE`] octets.
pub const ORDER_NOT_READABLE: &str = "order-not-readable";

/// Refusal: `version` is not [`VERSION`].
pub const VERSION_NOT_SUPPORTED: &str = "version-not-supported";

/// Refusal: `order` is none of this service's.
pub const ORDER_UNKNOWN: &str = "order-unknown";

/// Refusal: `id` has not the form of an id.
pub const ID_NOT_ALLOWED: &str = "id-not-allowed";

/// Refusal: `tree` has not the form of an id.
pub const TREE_NOT_ALLOWED: &str = "tree-not-allowed";

/// Refusal: `commit` is not 40 or 64 of `0-9a-f`.
pub const COMMIT_NOT_ALLOWED: &str = "commit-not-allowed";

/// Refusal: `name` has not the form of an id.
pub const NAME_NOT_ALLOWED: &str = "name-not-allowed";

/// Refusal: an earlier order had this id and another tree, commit or name.
pub const ID_HAS_OTHER_CONTENT: &str = "id-has-other-content";

/// Refusal: no order had this id.
pub const ID_UNKNOWN: &str = "id-unknown";

/// Refusal: no folder of the settings has a tree of this name.
pub const TREE_UNKNOWN: &str = "tree-unknown";

/// Refusal: the repository of the tree has no check of this name.
pub const CHECK_UNKNOWN: &str = "check-unknown";

/// Refusal: the tree holds another commit. A lasting one: it is the first
/// answer of its id.
pub const COMMIT_NOT_HELD: &str = "commit-not-held";

/// Refusal: the commit cannot be checked in the daemon's sandbox: it holds
/// a symbolic link on the way from its top directory to the target
/// directory of the check. A lasting one: it is the first answer of its id,
/// and every order for that commit and that check gets it.
pub const COMMIT_NOT_CHECKABLE: &str = "commit-not-checkable";

/// Refusal: the pool takes no job for the check: the daemon is stopping,
/// or the check needs a device this host has not.
pub const POOL_CANNOT_TAKE: &str = "pool-cannot-take";

/// Refusal: the service could not carry the order out.
pub const SERVICE_FAILED: &str = "service-failed";

/// Refusal of `show`: a caller with another certificate ordered the check
/// of this id.
pub const ID_OF_OTHER_CALLER: &str = "id-of-other-caller";

/// Refusal of `show`: the check of this id has not ended.
pub const CHECK_NOT_ENDED: &str = "check-not-ended";

/// Refusal of `show`: the check of this id has no result. Nothing works
/// on its order, or the first answer of the id is a lasting refusal.
pub const CHECK_WITHOUT_RESULT: &str = "check-without-result";

/// Refusal of `show`: the daemon has not the output of the check as it
/// wrote it. The bound of the settings removed the file, somebody removed
/// or changed it, or none was written.
pub const OUTPUT_GONE: &str = "output-gone";

/// What the order of a check names beside its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The name of the tree.
    pub tree: String,
    /// The full commit the tree is to hold.
    pub commit: String,
    /// The name of the check.
    pub name: String,
}

/// An order, with every field in its form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Order {
    /// Run the named check on the commit of the tree.
    Check {
        /// The caller's id of the order.
        id: String,
        /// What it names.
        check: Check,
    },
    /// Say what became of the order with this id.
    Look {
        /// The id asked about.
        id: String,
    },
    /// Name the file with the output of the ended check of this id.
    Show {
        /// The id of the order of the check.
        id: String,
    },
}

/// The file with the output of an ended check, as an answer names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown<'a> {
    /// The path of the file.
    pub path: &'a str,
    /// Its length in octets.
    pub length: u64,
    /// Its SHA-256, 64 of `0-9a-f`.
    pub sha256: &'a str,
    /// The octets of the output that the limit left out of the file.
    pub left_out: u64,
}

/// A line that is refused as it is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    /// The order of the line, when it is one of this service's.
    pub order: Option<&'static str>,
    /// The id of the line, when it has the form of one.
    pub id: Option<String>,
    /// The name of the refusal.
    pub refusal: &'static str,
}

/// What became of an order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// The check has not ended.
    Running {
        /// The job of the check.
        job: i64,
    },
    /// The order was saved and did not end, and nothing works on it.
    Interrupted {
        /// The job of the check.
        job: i64,
    },
    /// The first answer of the id was a lasting refusal.
    Refused {
        /// The name of the refusal.
        refusal: String,
    },
    /// The check ended.
    Ended {
        /// The job of the check.
        job: i64,
        /// The commit the check ran on.
        commit: String,
        /// The changed files where the check ran, before its command.
        changed_at_start: u64,
        /// The changed files there after its command.
        changed_at_end: u64,
        /// The exit code of the command.
        exit: i32,
    },
}

/// Whether `s` has the form of an id: 1 to 64 of `a-z0-9-`, not starting
/// with `-`.
pub fn is_id(s: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    (1..=64).contains(&s.len()) && !s.starts_with('-') && s.bytes().all(allowed)
}

/// Whether `s` is a full commit: 40 or 64 of `0-9a-f`.
pub fn is_commit(s: &str) -> bool {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    matches!(s.len(), 40 | 64) && s.bytes().all(hex)
}

/// The fields a line may have. A field of another name or a second field
/// of one name fails the reading of the line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    version: Option<Value>,
    order: Option<Value>,
    id: Option<Value>,
    tree: Option<Value>,
    commit: Option<Value>,
    name: Option<Value>,
}

/// The order of this service that `name` names.
fn listed(name: &str) -> Option<&'static str> {
    match name {
        CHECK => Some(CHECK),
        LOOK => Some(LOOK),
        SHOW => Some(SHOW),
        _ => None,
    }
}

/// Reads the line of an order, without its line feed. The checks come in
/// one order: the line and its fields, the version, the order, then the
/// form of each field.
pub fn parse(line: &[u8]) -> Result<Order, Refused> {
    let unreadable = Refused {
        order: None,
        id: None,
        refusal: ORDER_NOT_READABLE,
    };
    // An object: a list of the same values in the same order is none.
    if line.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(unreadable);
    }
    let Ok(l) = serde_json::from_slice::<Line>(line) else {
        return Err(unreadable);
    };
    let named = l.order.as_ref().and_then(Value::as_str);
    let given = l.id.as_ref().and_then(Value::as_str);
    let order = named.and_then(listed);
    let refused = |refusal| Refused {
        order,
        id: given.filter(|id| is_id(id)).map(str::to_string),
        refusal,
    };
    let (Some(version), Some(named), Some(id)) = (&l.version, named, given) else {
        return Err(refused(ORDER_NOT_READABLE));
    };
    if !version.is_number() {
        return Err(refused(ORDER_NOT_READABLE));
    }
    if version.as_i64() != Some(VERSION) {
        return Err(refused(VERSION_NOT_SUPPORTED));
    }
    let fields = [&l.tree, &l.commit, &l.name].map(|f| f.as_ref().map(Value::as_str));
    match (listed(named), fields) {
        (None, _) => Err(refused(ORDER_UNKNOWN)),
        (Some(asks @ (LOOK | SHOW)), [None, None, None]) => {
            if !is_id(id) {
                return Err(refused(ID_NOT_ALLOWED));
            }
            let id = id.to_string();
            Ok(if asks == SHOW {
                Order::Show { id }
            } else {
                Order::Look { id }
            })
        }
        (Some(CHECK), [Some(Some(tree)), Some(Some(commit)), Some(Some(name))]) => {
            if !is_id(id) {
                return Err(refused(ID_NOT_ALLOWED));
            }
            if !is_id(tree) {
                return Err(refused(TREE_NOT_ALLOWED));
            }
            if !is_commit(commit) {
                return Err(refused(COMMIT_NOT_ALLOWED));
            }
            if !is_id(name) {
                return Err(refused(NAME_NOT_ALLOWED));
            }
            Ok(Order::Check {
                id: id.to_string(),
                check: Check {
                    tree: tree.to_string(),
                    commit: commit.to_string(),
                    name: name.to_string(),
                },
            })
        }
        _ => Err(refused(ORDER_NOT_READABLE)),
    }
}

/// The start of an answer, up to the order and the id it names.
fn head(ok: bool, order: Option<&str>, id: Option<&str>) -> String {
    let mut s = format!(r#"{{"version":{VERSION},"service":"{SERVICE}","ok":{ok}"#);
    if let Some(order) = order {
        let _ = write!(s, r#","order":"{order}""#);
    }
    if let Some(id) = id {
        let _ = write!(s, r#","id":"{id}""#);
    }
    s
}

/// The line of a refusal, without its line feed: the name and nothing
/// else. `order` and `id` are the line's own when it had readable ones.
pub fn refusal(order: Option<&str>, id: Option<&str>, refusal: &str) -> String {
    let mut s = head(false, order, id);
    let _ = write!(s, r#","refusal":"{refusal}"}}"#);
    s
}

/// The line that answers the order `order` with the id `id` by `state`,
/// without its line feed.
pub fn answer(order: &str, id: &str, state: &State) -> String {
    let mut s = head(true, Some(order), Some(id));
    let _ = match state {
        State::Running { job } => write!(s, r#","state":"running","job":{job}"#),
        State::Interrupted { job } => write!(s, r#","state":"interrupted","job":{job}"#),
        State::Refused { refusal } => {
            write!(s, r#","state":"refused","refusal":"{refusal}""#)
        }
        State::Ended {
            job,
            commit,
            changed_at_start,
            changed_at_end,
            exit,
        } => write!(
            s,
            r#","state":"ended","job":{job},"commit":"{commit}","changed_at_start":{changed_at_start},"changed_at_end":{changed_at_end},"exit":{exit}"#
        ),
    };
    s.push('}');
    s
}

/// The line that answers the order `show` of the id `id` with the file
/// `shown`, without its line feed; `None` when the line would be longer
/// than [`MAX_LINE`] with it. The path is written as JSON writes a string;
/// the other fields are numbers and a name of hex digits.
pub fn shown(id: &str, shown: &Shown<'_>) -> Option<String> {
    let path = serde_json::to_string(shown.path).ok()?;
    let mut s = head(true, Some(SHOW), Some(id));
    let (length, sha256, left_out) = (shown.length, shown.sha256, shown.left_out);
    let _ = write!(
        s,
        r#","state":"{SHOWN}","path":{path},"length":{length},"sha256":"{sha256}","left_out":{left_out}}}"#
    );
    (s.len() < MAX_LINE).then_some(s)
}

/// The fields of a first answer that say what became of its order.
#[derive(Deserialize)]
struct First {
    ok: bool,
    state: Option<String>,
    job: Option<i64>,
    commit: Option<String>,
    changed_at_start: Option<u64>,
    changed_at_end: Option<u64>,
    exit: Option<i32>,
    refusal: Option<String>,
}

/// What the saved first answer `line` of an id says became of its order:
/// the check ended, or the order got a lasting refusal.
pub fn first(line: &str) -> Option<State> {
    let f: First = serde_json::from_str(line).ok()?;
    if !f.ok {
        let refusal = f.refusal.filter(|r| is_id(r))?;
        return Some(State::Refused { refusal });
    }
    if f.state.as_deref() != Some("ended") {
        return None;
    }
    Some(State::Ended {
        job: f.job?,
        commit: f.commit.filter(|c| is_commit(c))?,
        changed_at_start: f.changed_at_start?,
        changed_at_end: f.changed_at_end?,
        exit: f.exit?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "921c02b5673b6fad05031ec80548cdbb8ca9efbe";

    fn check_line(extra: &str) -> String {
        format!(
            r#"{{"version":1,"order":"check","id":"o-1","tree":"t1","commit":"{COMMIT}","name":"clippy"{extra}}}"#
        )
    }

    fn refusal_of(line: &str) -> Refused {
        parse(line.as_bytes()).unwrap_err()
    }

    #[test]
    fn the_order_of_a_check_is_read_with_its_fields() {
        let order = parse(check_line("").as_bytes()).unwrap();
        let want = Order::Check {
            id: "o-1".into(),
            check: Check {
                tree: "t1".into(),
                commit: COMMIT.into(),
                name: "clippy".into(),
            },
        };
        assert_eq!(order, want);
        let look = parse(br#"{"version":1,"order":"look","id":"o-1"}"#).unwrap();
        assert_eq!(look, Order::Look { id: "o-1".into() });
    }

    #[test]
    fn a_line_with_an_unknown_a_missing_or_a_repeated_field_is_not_readable() {
        let unknown = refusal_of(&check_line(r#","more":1"#));
        assert_eq!(unknown.refusal, ORDER_NOT_READABLE);
        // The line was not read: the answer names no order and no id.
        assert_eq!((unknown.order, unknown.id), (None, None));
        let repeated = refusal_of(&check_line(r#","id":"o-2""#));
        assert_eq!(repeated.refusal, ORDER_NOT_READABLE);
        let missing = refusal_of(r#"{"version":1,"order":"check","id":"o-1","tree":"t1"}"#);
        assert_eq!(missing.refusal, ORDER_NOT_READABLE);
        // What the line had readable, the answer names.
        assert_eq!(missing.order, Some(CHECK));
        assert_eq!(missing.id.as_deref(), Some("o-1"));
        let too_much = refusal_of(r#"{"version":1,"order":"look","id":"o-1","tree":"t1"}"#);
        assert_eq!(too_much.refusal, ORDER_NOT_READABLE);
        let list = r#"[1,"look","o-1",null,null,null]"#;
        for line in [
            "",
            "[]",
            list,
            "1",
            r#"{"version":1}"#,
            "{} {}",
            "\u{feff}{}",
        ] {
            assert_eq!(refusal_of(line).refusal, ORDER_NOT_READABLE, "{line}");
        }
        let text = refusal_of(r#"{"version":"1","order":"look","id":"o-1"}"#);
        assert_eq!(text.refusal, ORDER_NOT_READABLE);
    }

    #[test]
    fn each_field_out_of_its_form_has_a_refusal_of_its_own() {
        let version = refusal_of(r#"{"version":2,"order":"look","id":"o-1"}"#);
        assert_eq!(version.refusal, VERSION_NOT_SUPPORTED);
        let order = refusal_of(r#"{"version":1,"order":"make","id":"o-1"}"#);
        assert_eq!(order.refusal, ORDER_UNKNOWN);
        // An order that is none of the service's is not named again.
        assert_eq!(order.order, None);
        let id = refusal_of(r#"{"version":1,"order":"look","id":"-o"}"#);
        assert_eq!((id.refusal, id.id), (ID_NOT_ALLOWED, None));
        let line = |tree: &str, commit: &str, name: &str| {
            format!(
                r#"{{"version":1,"order":"check","id":"o-1","tree":"{tree}","commit":"{commit}","name":"{name}"}}"#
            )
        };
        let tree = refusal_of(&line("../t1", COMMIT, "clippy"));
        assert_eq!(tree.refusal, TREE_NOT_ALLOWED);
        let short = refusal_of(&line("t1", "921c02b", "clippy"));
        assert_eq!(short.refusal, COMMIT_NOT_ALLOWED);
        let upper = refusal_of(&line("t1", &COMMIT.to_uppercase(), "clippy"));
        assert_eq!(upper.refusal, COMMIT_NOT_ALLOWED);
        let name = refusal_of(&line("t1", COMMIT, "cargo test"));
        assert_eq!(name.refusal, NAME_NOT_ALLOWED);
    }

    #[test]
    fn the_form_of_an_id_is_1_to_64_of_a_small_alphabet() {
        assert!(is_id("a"));
        assert!(is_id("wt-1f2e3d4c5b6a"));
        assert!(is_id(&"a".repeat(64)));
        for bad in ["", "-a", "A", "a_b", "a.b", "a/b", "a b", "ä"] {
            assert!(!is_id(bad), "{bad}");
        }
        assert!(!is_id(&"a".repeat(65)));
        assert!(is_commit(&"0".repeat(64)));
        assert!(!is_commit(&"0".repeat(41)));
    }

    #[test]
    fn an_answer_has_its_fields_in_one_order_and_no_space() {
        let running = answer(LOOK, "o-1", &State::Running { job: 7 });
        assert_eq!(
            running,
            r#"{"version":1,"service":"slot","ok":true,"order":"look","id":"o-1","state":"running","job":7}"#
        );
        let ended = State::Ended {
            job: 7,
            commit: COMMIT.into(),
            changed_at_start: 0,
            changed_at_end: 2,
            exit: 124,
        };
        let line = answer(CHECK, "o-1", &ended);
        let want = format!(
            r#"{{"version":1,"service":"slot","ok":true,"order":"check","id":"o-1","state":"ended","job":7,"commit":"{COMMIT}","changed_at_start":0,"changed_at_end":2,"exit":124}}"#
        );
        assert_eq!(line, want);
        // The saved first answer says what became of the order.
        assert_eq!(first(&line), Some(ended));
        let refused = refusal(Some(CHECK), Some("o-1"), COMMIT_NOT_HELD);
        assert_eq!(
            refused,
            r#"{"version":1,"service":"slot","ok":false,"order":"check","id":"o-1","refusal":"commit-not-held"}"#
        );
        let lasting = State::Refused {
            refusal: COMMIT_NOT_HELD.into(),
        };
        assert_eq!(first(&refused), Some(lasting.clone()));
        assert_eq!(
            answer(LOOK, "o-1", &lasting),
            r#"{"version":1,"service":"slot","ok":true,"order":"look","id":"o-1","state":"refused","refusal":"commit-not-held"}"#
        );
        assert_eq!(
            refusal(None, None, ORDER_NOT_READABLE),
            r#"{"version":1,"service":"slot","ok":false,"refusal":"order-not-readable"}"#
        );
        assert_eq!(first(&running), None);
    }

    #[test]
    fn the_order_show_has_an_id_and_no_other_field() {
        let show = parse(br#"{"version":1,"order":"show","id":"o-1"}"#).unwrap();
        assert_eq!(show, Order::Show { id: "o-1".into() });
        let more = refusal_of(r#"{"version":1,"order":"show","id":"o-1","tree":"t1"}"#);
        assert_eq!((more.refusal, more.order), (ORDER_NOT_READABLE, Some(SHOW)));
        let id = refusal_of(r#"{"version":1,"order":"show","id":"O-1"}"#);
        assert_eq!((id.refusal, id.order), (ID_NOT_ALLOWED, Some(SHOW)));
    }

    #[test]
    fn the_answer_of_a_show_names_the_file_and_is_one_line_of_the_frame() {
        fn file<'a>(path: &'a str, sha256: &'a str) -> Shown<'a> {
            Shown {
                path,
                length: 27,
                sha256,
                left_out: 3,
            }
        }
        let sha256 = "0".repeat(64);
        let line = shown("o-1", &file("/state/orders-1/output/o-1", &sha256)).unwrap();
        let want = format!(
            r#"{{"version":1,"service":"slot","ok":true,"order":"show","id":"o-1","state":"shown","path":"/state/orders-1/output/o-1","length":27,"sha256":"{sha256}","left_out":3}}"#
        );
        assert_eq!(line, want);
        // A path is written as JSON writes a string: the line stays one
        // object on one line.
        let quoted = shown("o-1", &file("/a \"b\"\n/o-1", &sha256)).unwrap();
        assert!(quoted.contains(r#""path":"/a \"b\"\n/o-1","#), "{quoted}");
        assert!(!quoted.contains('\n'), "{quoted}");
        // A line that would be longer than the frame has is not made.
        let long = format!("/{}", "a".repeat(MAX_LINE));
        assert_eq!(shown("o-1", &file(&long, &sha256)), None);
        // The answer of a show is no first answer of an id.
        assert_eq!(first(&line), None);
    }
}
