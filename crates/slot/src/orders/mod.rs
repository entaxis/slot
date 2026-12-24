//! Orders from a program: a named check on one commit of a tree.
//!
//! A caller that can only open a TLS connection and send and receive
//! octets orders a check by an id of its own, the name of a tree, the full
//! commit and the name of the check, and reads the result with the job.
//! What a check runs is a setting of the service: an order selects a tree
//! and a check by name, and no text of it is an argument of any command.
//!
//! The listener is off unless a settings file names it ([`settings`]). It
//! listens on a loopback address and asks every caller for a certificate
//! ([`tls`]). An order and its answer are one line each ([`frame`]). The
//! id of an order is its key: it is saved before the daemon acts
//! ([`rows`]), a known id reads its first answer again, and the same id
//! with other content is refused. The check runs as a job of the pool, in
//! a copy of the commit ([`tree`]). Before the copy is brought back to
//! its commit, the daemon's user gets the rights on the directories that
//! are emptied ([`rights`]). The end of what the check's command says is
//! kept in a file of its id, which the order `show` names ([`output`]).
//!
//! The daemon's side, which queues the job and answers the lines, is in
//! [`crate::server`].

pub mod frame;
pub mod output;
pub mod rights;
pub mod rows;
pub mod settings;
pub mod tls;
pub mod tree;

pub use settings::Settings;

/// What the `client` of the record of a check's job begins with, before
/// the id of its order. The `client` of every other job is `host:pid`,
/// with no space in it.
const CLIENT: &str = "order ";

/// The `client` of the record of the job that is the check of the order
/// `id`.
pub fn client(id: &str) -> String {
    format!("{CLIENT}{id}")
}

/// Whether a record with this `client` says that its job is the check of
/// an order. Such a record carries its project, the repository of the
/// settings: nobody asks git for it.
pub fn is_check(client: &str) -> bool {
    client.starts_with(CLIENT)
}
