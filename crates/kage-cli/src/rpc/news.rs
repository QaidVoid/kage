//! What the host tells every connected kage client, whichever of them
//! caused it: that the models, the user's config or the recorded sessions
//! changed.

use std::collections::{BTreeSet, HashMap};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use kage_acp::acp::SessionsChanged;
use kage_acp::agent::AgentPeer;
use kage_core::sync::lock;

/// How long changes are gathered before the clients hear of them, so a
/// burst of them is one message.
const GATHER: Duration = Duration::from_millis(150);

/// The listening clients by connection.
type Listeners = Arc<Mutex<HashMap<u64, AgentPeer>>>;

/// One change to tell the clients of.
enum Item {
    /// The models that can run.
    Models,
    /// The user's config, which holds the pins and the other marks too.
    Config,
    /// The recorded sessions, with the one that was deleted if any.
    Sessions(Option<String>),
}

/// Sends the news of one host to its clients, from a thread of its own
/// because a client that stopped reading blocks a write until its timeout.
/// The thread ends with this.
pub(super) struct News {
    listeners: Listeners,
    items: Sender<Item>,
}

impl News {
    /// Starts the thread that sends.
    pub(super) fn start() -> Self {
        let listeners = Listeners::default();
        let (items, queue) = mpsc::channel();
        let peers = Arc::clone(&listeners);
        let _ = thread::Builder::new()
            .name("kage-rpc-news".to_owned())
            .spawn(move || send(&queue, &peers));
        Self { listeners, items }
    }

    /// Tells the client of `connection` from now on.
    pub(super) fn listen(&self, connection: u64, peer: AgentPeer) {
        lock(&self.listeners).insert(connection, peer);
    }

    /// Stops telling the client of `connection`, which is gone.
    pub(super) fn stop_listening(&self, connection: u64) {
        lock(&self.listeners).remove(&connection);
    }

    /// The models may have changed.
    pub(super) fn models(&self) {
        let _ = self.items.send(Item::Models);
    }

    /// The user's config or marks changed.
    pub(super) fn config(&self) {
        let _ = self.items.send(Item::Config);
    }

    /// A recorded session is new, was renamed or was worked on.
    pub(super) fn sessions(&self) {
        let _ = self.items.send(Item::Sessions(None));
    }

    /// The recorded session `id` was deleted.
    pub(super) fn session_deleted(&self, id: &str) {
        let _ = self.items.send(Item::Sessions(Some(id.to_owned())));
    }
}

/// Sends what arrives on `queue` to `listeners` until the host is gone.
fn send(queue: &Receiver<Item>, listeners: &Listeners) {
    while let Ok(first) = queue.recv() {
        thread::sleep(GATHER);
        let (mut models, mut config) = (false, false);
        let mut sessions: Option<BTreeSet<String>> = None;
        for item in std::iter::once(first).chain(queue.try_iter()) {
            match item {
                Item::Models => models = true,
                Item::Config => config = true,
                Item::Sessions(deleted) => sessions.get_or_insert_default().extend(deleted),
            }
        }
        let sessions = sessions.map(|deleted| {
            let deleted = deleted.into_iter().collect();
            serde_json::json!(SessionsChanged { deleted })
        });
        let peers: Vec<AgentPeer> = lock(listeners).values().cloned().collect();
        for peer in peers {
            if models {
                let _ = peer.notify("_kage/models/changed", serde_json::json!({}));
            }
            if config {
                let _ = peer.notify("_kage/config/changed", serde_json::json!({}));
            }
            if let Some(changed) = &sessions {
                let _ = peer.notify("_kage/sessions/changed", changed.clone());
            }
        }
    }
}
