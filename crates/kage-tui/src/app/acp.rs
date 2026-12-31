//! The App's intake for an ACP connection.
//!
//! An ACP connection pumps frames on its own thread: the transcript
//! folds straight into the [`SharedBuffer`] the App draws, and the
//! signals the connection fabricates reach the App through the engine
//! event channel. What that thread cannot apply itself, because it
//! takes `&mut App`, waits in an [`AcpFeed`] the loop drains each
//! pass: plugin commands for the `:` palette, the keymap the snapshot
//! offers, status entries plugins set, and the root buffer of a
//! session the connection moved onto or replaced, which waits for that
//! session's `SessionAdopted` event.

use super::*;

use kage_core::keymap::Keymap;

/// What an [`AcpFeed`] hands over, one drain at a time. Every field is
/// delivered only when it changed, so an empty update is the norm.
#[derive(Default)]
pub struct AcpUpdate {
    /// The plugin commands the attached `_kage/ui` offers, for
    /// [`App::set_plugin_commands`].
    pub commands: Option<Vec<crate::command::PluginCommand>>,
    /// The keymap the attached `_kage/ui` offers, rebuilt. `None` when
    /// the snapshot does not rebuild, which keeps what the App routes
    /// with.
    pub keymap: Option<Keymap>,
    /// The buffer to draw from now on: a replaced session replays over
    /// a clean slate, so the App must adopt the connection's fresh one.
    pub root_buffer: Option<SharedBuffer>,
    /// Status entries plugins set, by key, for the status bar.
    pub status: Option<Vec<(String, String)>>,
    /// Whether a package completes what the user types.
    pub packages_complete: Option<bool>,
    /// What packages offer to follow a text, which is only shown while
    /// that text still stands before the cursor.
    pub completions: Option<(String, Vec<crate::overlay::completion::AutocompleteItem>)>,
    /// Text a package command inserts into the prompt draft.
    pub draft: String,
}

/// A source of [`AcpUpdate`]s the App drains between event polls.
/// Shared with the connection's pump thread, which fills it; `take`
/// hands over and clears what is waiting.
pub trait AcpFeed: Send + Sync {
    /// Hand over what is waiting, leaving nothing behind.
    fn take(&self) -> AcpUpdate;
}

impl App {
    /// Wire the feed an ACP connection fills. Without one, draining is
    /// a no-op and the App behaves exactly as on the engine path.
    pub fn set_acp_feed(&mut self, feed: std::sync::Arc<dyn AcpFeed>) {
        self.acp_feed = Some(feed);
    }

    /// Take the feed's update and apply it. Returns whether anything
    /// changed on screen.
    pub(crate) fn drain_acp_feed(&mut self) -> bool {
        let Some(feed) = self.acp_feed.as_ref() else {
            return false;
        };
        let update = feed.take();
        let mut changed = false;
        if let Some(commands) = update.commands {
            self.set_plugin_commands(commands);
            changed = true;
        }
        if let Some(keymap) = update.keymap {
            if let Some(overlay) = &mut self.keys_overlay {
                overlay.refresh(&keymap);
            }
            *lock(&self.keymap) = keymap;
            self.sequencer.clear();
            changed = true;
        }
        if let Some(status) = update.status {
            self.plugin_status_cache = status;
            changed = true;
        }
        if let Some(complete) = update.packages_complete {
            self.packages_complete = complete;
        }
        if let Some((text, items)) = update.completions {
            changed |= self.offer_completions(&text, items);
        }
        if !update.draft.is_empty() {
            self.input.insert_text(&update.draft);
            self.refresh_input_completion();
            changed = true;
        }
        if let Some(buffer) = update.root_buffer {
            self.adopted_buffer = Some(buffer);
        }
        changed
    }

    /// Show the session the connection's store moved the main view
    /// onto, or the transcript it replaced in place. The store already
    /// holds the blocks, handed over through the feed, so only the
    /// view's session state resets: agent views, focus, search and, on
    /// a switch, the pending prompts and run indicators of the session
    /// left. The composer keeps what is being typed.
    pub(crate) fn session_adopted(&mut self, session: kage_core::SessionId) {
        self.opening = None;
        self.expected_session_changes = 0;
        self.clear_approvals();
        self.draft_generation = self.draft_generation.wrapping_add(1);
        let switched = self.active_session != Some(session);
        self.set_focus(None);
        self.reset_session_ui();
        self.active_session = Some(session);
        self.status_session_id = Some(session.to_string().chars().take(8).collect());
        if let Some(buffer) = self.adopted_buffer.take() {
            self.root_buffer = buffer;
        } else if let Some(log) = &self.host_log {
            lock(log).log(
                kage_plugin::LogLevel::Warn,
                &format!(
                    "session {session} adopted with no buffer handed; keeping the transcript on screen"
                ),
            );
        }
        self.buffer = Arc::clone(&self.root_buffer);
        self.draw_snapshot = None;
        lock(&self.buffer).invalidate_all_heights();
        self.agents.clear();
        self.agent_buffers.clear();
        self.evicted_agents.clear();
        self.drafts.clear();
        if switched {
            self.pending.clear();
            self.swarm_oneshot = None;
            self.compacting = None;
            self.pending_compaction_before = None;
        }
        self.on_session_changed();
    }

    /// Asks the connection to open another session, shown as opening
    /// until it is adopted or the open fails. Resuming the session on
    /// screen opens nothing.
    pub(crate) fn open_session(&mut self, request: RunRequest) {
        let current = self.active_session.map(|id| id.to_string());
        let stays = matches!(&request, RunRequest::ResumeSession(path)
            if path.file_stem().and_then(|stem| stem.to_str()) == current.as_deref());
        let sent = self.send_request(request);
        if stays && sent.is_ok() {
            self.expected_session_changes = self.expected_session_changes.saturating_sub(1);
        }
        if sent.is_ok() && !stays {
            self.opening = Some(std::time::Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::PluginCommand;

    /// A feed that hands out its update once, the way a real pump
    /// fills and clears it.
    struct Fixed(std::sync::Mutex<Option<AcpUpdate>>);

    impl AcpFeed for Fixed {
        fn take(&self) -> AcpUpdate {
            self.0.lock().unwrap().take().unwrap_or_default()
        }
    }

    /// A one-mapping keymap, rebuilt the way the snapshot's mappings
    /// rebuild.
    fn one_mapping_keymap() -> Keymap {
        let mut keymap = Keymap::new();
        keymap
            .replace_with(&[kage_core::keymap::MappingData {
                mode: "n".to_owned(),
                lhs: "<C-x>g".to_owned(),
                rhs: kage_core::keymap::RhsData::Command {
                    line: ":echo hi".to_owned(),
                },
                desc: Some("say hi".to_owned()),
                group: None,
                owner: "test".to_owned(),
            }])
            .unwrap();
        keymap
    }

    #[test]
    fn a_drain_applies_every_delivered_field() {
        let sent_buffer = crate::events::shared_buffer();
        let mut app = App::new(crate::events::shared_buffer(), std::sync::mpsc::channel().0);
        app.set_acp_feed(std::sync::Arc::new(Fixed(std::sync::Mutex::new(Some(
            AcpUpdate {
                commands: Some(vec![PluginCommand {
                    name: "greet".to_owned(),
                    aliases: Vec::new(),
                    is_override: false,
                    description: "say hi".to_owned(),
                    args: Vec::new(),
                }]),
                keymap: Some(one_mapping_keymap()),
                root_buffer: Some(Arc::clone(&sent_buffer)),
                status: Some(vec![("mood".to_owned(), "fine".to_owned())]),
                draft: "from a package".to_owned(),
                ..AcpUpdate::default()
            },
        )))));
        assert!(app.drain_acp_feed());
        assert!(
            app.plugin_command_specs
                .iter()
                .any(|spec| spec.name == "greet")
        );
        assert_eq!(lock(&app.keymap).to_data().len(), 1);
        assert_eq!(
            app.plugin_status_cache,
            [("mood".to_owned(), "fine".to_owned())]
        );
        assert_eq!(app.input.text(), "from a package");
        assert!(
            !Arc::ptr_eq(&app.root_buffer, &sent_buffer),
            "the buffer waits for its session's adoption"
        );
        app.session_adopted(kage_core::SessionId::new());
        assert!(
            Arc::ptr_eq(&app.root_buffer, &sent_buffer),
            "the app draws the feed's buffer once adopted"
        );
        assert!(!app.drain_acp_feed(), "a second drain takes nothing");
    }

    #[test]
    fn an_empty_feed_changes_nothing() {
        let mut app = App::new(crate::events::shared_buffer(), std::sync::mpsc::channel().0);
        app.set_acp_feed(std::sync::Arc::new(Fixed(std::sync::Mutex::new(Some(
            AcpUpdate::default(),
        )))));
        assert!(!app.drain_acp_feed());
    }

    #[test]
    fn a_focused_agent_does_not_page_the_main_transcript() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(crate::events::shared_buffer(), tx);
        app.set_acp_feed(std::sync::Arc::new(Fixed(std::sync::Mutex::new(Some(
            AcpUpdate::default(),
        )))));
        let main = kage_core::SessionId::new();
        let child = kage_core::SessionId::new();
        app.active_session = Some(main);
        app.agent_buffers
            .insert(child, crate::events::shared_buffer());
        app.set_focus(Some(child));
        app.set_scroll(0);
        assert!(
            rx.try_recv().is_err(),
            "an agent view is live and has no stored page to load"
        );
    }

    /// Adopting another session leaves the agent view and the agents
    /// of the session left, shows the handed buffer, and takes the new
    /// session's id for the status line and the session picker.
    #[test]
    fn adopting_a_session_resets_the_view_onto_its_buffer() {
        let fresh = crate::events::shared_buffer();
        let mut app = App::new(crate::events::shared_buffer(), std::sync::mpsc::channel().0);
        let old = kage_core::SessionId::new();
        app.active_session = Some(old);
        app.focus = Some(kage_core::SessionId::new());
        app.pending.push((
            None,
            crate::view::PendingPrompt {
                text: "hi".into(),
                queued: true,
            },
        ));
        app.adopted_buffer = Some(Arc::clone(&fresh));
        let new = kage_core::SessionId::new();
        app.session_adopted(new);
        assert_eq!(app.focus, None);
        assert!(Arc::ptr_eq(&app.buffer, &fresh));
        assert!(Arc::ptr_eq(&app.root_buffer, &fresh));
        assert_eq!(app.active_session, Some(new));
        assert_eq!(
            app.status_session_id.as_deref(),
            Some(&new.to_string()[..8])
        );
        assert!(app.pending.is_empty(), "the old session's pending rows go");
    }

    /// `/new` shows the session opening until it is adopted, and a
    /// prompt typed meanwhile waits as a pending row.
    #[test]
    fn a_session_shows_opening_until_it_is_adopted() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut app = App::new(crate::events::shared_buffer(), tx);
        app.open_session(RunRequest::NewSession);
        assert!(matches!(rx.try_recv(), Ok(RunRequest::NewSession)));
        let label = app.activity_label(&lock(&app.buffer), 80).unwrap();
        assert!(label.starts_with("Opening session"), "{label}");
        app.send_prompt("hello".into(), Vec::new(), Box::default(), false, None);
        assert_eq!(app.pending.len(), 1);
        app.session_adopted(kage_core::SessionId::new());
        assert!(app.opening.is_none());
        assert!(app.activity_label(&lock(&app.buffer), 80).is_none());
    }

    /// A failed open ends the opening state, and resuming the session
    /// on screen never starts one.
    #[test]
    fn a_failed_or_needless_open_shows_no_opening() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(crate::events::shared_buffer(), tx);
        app.open_session(RunRequest::NewSession);
        app.apply_envelope(kage_core::protocol::Envelope {
            session: kage_core::SessionId::new(),
            seq: 0,
            event: kage_core::protocol::HostEvent::OpenFailed.into(),
        });
        assert!(app.opening.is_none());
        let current = kage_core::SessionId::new();
        app.active_session = Some(current);
        app.open_session(RunRequest::ResumeSession(std::path::PathBuf::from(
            format!("/sessions/{current}.jsonl"),
        )));
        assert!(app.opening.is_none());
    }

    /// A resume of the session on screen opens nothing, so it must not
    /// let a late unknown session take over either.
    #[test]
    fn a_needless_resume_does_not_adopt_a_late_unknown_session() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut app = App::new(crate::events::shared_buffer(), tx);
        let current = kage_core::SessionId::new();
        app.active_session = Some(current);
        app.open_session(RunRequest::ResumeSession(std::path::PathBuf::from(
            format!("/sessions/{current}.jsonl"),
        )));
        app.apply_envelope(kage_core::protocol::Envelope {
            session: kage_core::SessionId::new(),
            seq: 0,
            event: kage_core::protocol::HostEvent::SessionChanged {
                path: "/sessions/late.jsonl".into(),
                title: None,
                timeline: Vec::new(),
                compacted_agents: Vec::new(),
            }
            .into(),
        });
        assert_eq!(app.active_session, Some(current));
    }

    /// The end of a compaction the connection reported clears the
    /// "Compacting" indicator.
    #[test]
    fn a_compaction_end_clears_the_indicator() {
        let mut app = App::new(crate::events::shared_buffer(), std::sync::mpsc::channel().0);
        app.compacting = Some((7, 3));
        app.apply_envelope(kage_core::protocol::Envelope {
            session: kage_core::SessionId::new(),
            seq: 0,
            event: kage_core::protocol::HostEvent::CompactionEnded.into(),
        });
        assert!(app.compacting.is_none());
    }

    /// An adoption with no buffer handed keeps the transcript on
    /// screen and logs once; with a buffer handed it logs nothing.
    #[test]
    fn an_adoption_without_a_buffer_is_logged() {
        struct Log(Arc<Mutex<Vec<String>>>);
        impl kage_plugin::HostLog for Log {
            fn notify(&mut self, _message: &str) {}

            fn log(&mut self, _level: kage_plugin::LogLevel, message: &str) {
                self.0.lock().unwrap().push(message.to_owned());
            }
        }
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let mut app = App::new(crate::events::shared_buffer(), std::sync::mpsc::channel().0);
        app.set_host_log(Arc::new(Mutex::new(
            Box::new(Log(Arc::clone(&recorded))) as Box<dyn kage_plugin::HostLog + Send>
        )));
        let adopted = |session| kage_core::protocol::Envelope {
            session,
            seq: 0,
            event: kage_core::protocol::HostEvent::SessionAdopted.into(),
        };
        app.apply_envelope(adopted(kage_core::SessionId::new()));
        assert_eq!(lock(&recorded).len(), 1);

        app.adopted_buffer = Some(crate::events::shared_buffer());
        app.apply_envelope(adopted(kage_core::SessionId::new()));
        assert_eq!(lock(&recorded).len(), 1);
    }

    /// Events the session left published before the switch still land
    /// in its buffer: the new buffer is drawn only once the adoption
    /// arrives, in order.
    #[test]
    fn events_before_the_adoption_stay_with_the_session_left() {
        let old_buffer = crate::events::shared_buffer();
        let fresh = crate::events::shared_buffer();
        let mut app = App::new(Arc::clone(&old_buffer), std::sync::mpsc::channel().0);
        let old = kage_core::SessionId::new();
        app.active_session = Some(old);
        app.adopted_buffer = Some(Arc::clone(&fresh));
        let notice = |session| kage_core::protocol::Envelope {
            session,
            seq: 0,
            event: kage_core::protocol::HostEvent::Notice {
                level: kage_core::protocol::NoticeLevel::Info,
                text: "late".into(),
                transient: false,
            }
            .into(),
        };
        app.apply_envelope(notice(old));
        let new = kage_core::SessionId::new();
        app.apply_envelope(kage_core::protocol::Envelope {
            session: new,
            seq: 0,
            event: kage_core::protocol::HostEvent::SessionAdopted.into(),
        });
        assert_eq!(lock(&old_buffer).blocks().len(), 1);
        assert!(lock(&fresh).blocks().is_empty());
    }
}
