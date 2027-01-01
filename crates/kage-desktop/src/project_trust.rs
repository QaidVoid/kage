//! What the project in view asks the user to trust it with.

use std::collections::HashSet;
use std::rc::Rc;

use kage_client::wire::ProjectAsks;

/// A project with settings or files kage ignores until the user trusts
/// them.
#[derive(Clone, Debug, PartialEq)]
pub struct TrustAsk {
    /// The project's directory.
    pub cwd: String,
    /// What it asks for.
    pub asks: Rc<ProjectAsks>,
}

/// The question about the project in view, and what became of it.
#[derive(Debug, Default)]
pub(crate) struct ProjectTrust {
    /// The session and the directory the host was asked about last.
    asked: Option<(Option<String>, String)>,
    /// What the host answered, if something waits for trust.
    waits: Option<TrustAsk>,
    /// The digests the user put off. They ask again in the next window.
    later: HashSet<String>,
}

impl ProjectTrust {
    /// Whether the host is to be asked about `cwd`, which `session` shows:
    /// once for every session and directory that comes into view.
    pub(crate) fn needs_asking(&mut self, session: Option<&str>, cwd: &str) -> bool {
        let view = Some((session.map(str::to_owned), cwd.to_owned()));
        let moved = self.asked != view;
        self.asked = view;
        moved
    }

    /// Asks the host again, because something it reads changed.
    pub(crate) fn ask_again(&mut self) {
        self.asked = None;
    }

    /// Takes the answer for `cwd`.
    pub(crate) fn answered(&mut self, cwd: &str, asks: Option<ProjectAsks>) {
        let Some(asks) = asks else {
            self.waits.take_if(|waits| waits.cwd == cwd);
            return;
        };
        self.waits = Some(TrustAsk {
            cwd: cwd.to_owned(),
            asks: Rc::new(asks),
        });
    }

    /// What the project in `cwd` asks for, unless the user put it off.
    pub(crate) fn of(&self, cwd: &str) -> Option<&TrustAsk> {
        self.waits
            .as_ref()
            .filter(|waits| waits.cwd == cwd && !self.later.contains(&waits.asks.digest))
    }

    /// Stops asking for what has this `digest`.
    pub(crate) fn put_off(&mut self, digest: &str) {
        self.later.insert(digest.to_owned());
    }
}
