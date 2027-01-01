//! Who plugin work runs for.
//!
//! One runtime can serve several sessions and clients, so plugin work
//! carries an [`Invocation`]: the session an engine hook or event belongs
//! to, and the client that invoked a command or key. A caller sets it
//! with [`Invocation::scope`] around its call into the runtime, and what
//! depends on a session reads [`Invocation::current`].

use std::cell::Cell;

use kage_core::{MessageId, SessionId};

/// The session and client a piece of plugin work runs for. Both are
/// `None` for work nothing in particular asked for, such as loading a
/// plugin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Invocation {
    /// The session an engine hook or event runs for, or the invoking
    /// client's active session.
    pub session: Option<SessionId>,
    /// The connection that invoked a command or keybinding.
    pub client: Option<u64>,
    /// The prompt that started the run an engine hook or event belongs to.
    pub prompt: Option<MessageId>,
}

thread_local! {
    static CURRENT: Cell<Invocation> = const {
        Cell::new(Invocation {
            session: None,
            client: None,
            prompt: None,
        })
    };
}

impl Invocation {
    /// The work for `session`, invoked by no client.
    #[must_use]
    pub fn session(session: SessionId) -> Self {
        Self {
            session: Some(session),
            ..Self::default()
        }
    }

    /// The work for the run of `session` that `prompt` started.
    #[must_use]
    pub fn run(session: SessionId, prompt: Option<MessageId>) -> Self {
        Self {
            prompt,
            ..Self::session(session)
        }
    }

    /// The invocation in effect on this thread.
    #[must_use]
    pub fn current() -> Self {
        CURRENT.with(Cell::get)
    }

    /// Run `f` with this invocation in effect on this thread, restoring the
    /// previous one afterwards. Work `f` queues on the runtime runs with it.
    pub fn scope<R>(self, f: impl FnOnce() -> R) -> R {
        let _entered = Entered::new(self);
        f()
    }
}

/// Puts an invocation in effect until dropped, on the thread that made it.
pub(crate) struct Entered(Invocation, std::marker::PhantomData<*const ()>);

impl Entered {
    pub(crate) fn new(invocation: Invocation) -> Self {
        Self(
            CURRENT.with(|current| current.replace(invocation)),
            std::marker::PhantomData,
        )
    }
}

impl Drop for Entered {
    fn drop(&mut self) {
        CURRENT.with(|current| current.set(self.0));
    }
}

/// Queued items, each with the session whose work queued it.
pub type Tagged<T> = Vec<(Option<SessionId>, T)>;

/// Take from `queue` the items `session`'s work queued and those no
/// session's work did, in order; with no session, take them all. Items
/// another session queued stay for that session.
pub(crate) fn drain_for<T>(queue: &mut Tagged<T>, session: Option<SessionId>) -> Vec<T> {
    let (mine, others) = std::mem::take(queue)
        .into_iter()
        .partition(|(owner, _)| session.is_none() || owner.is_none() || *owner == session);
    *queue = others;
    mine.into_iter().map(|(_, item)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scope_restores_the_outer_invocation() {
        let outer = Invocation::session(SessionId::new());
        let inner = Invocation {
            session: None,
            client: Some(3),
            prompt: None,
        };
        outer.scope(|| {
            inner.scope(|| assert_eq!(Invocation::current(), inner));
            assert_eq!(Invocation::current(), outer);
        });
        assert_eq!(Invocation::current(), Invocation::default());
    }

    #[test]
    fn a_session_drains_its_own_items_and_those_of_none() {
        let (a, b) = (SessionId::new(), SessionId::new());
        let mut queue: Tagged<&str> = vec![(Some(a), "a"), (Some(b), "b"), (None, "any")];
        assert_eq!(drain_for(&mut queue, Some(a)), ["a", "any"]);
        assert_eq!(drain_for(&mut queue, None), ["b"]);
        assert!(queue.is_empty());
    }
}
