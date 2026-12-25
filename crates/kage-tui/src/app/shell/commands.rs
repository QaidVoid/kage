//! The user-gesture path for scoped extension commands in the native
//! shell. A gesture offers one checked command to the dispatcher with the
//! editor state captured at press time; delivery runs outside any paint
//! and applies the proposal only when that state is unchanged. A raced
//! draft is preserved untouched and the proposal is held for recovery in
//! the capped event-state store. Nothing here sends a prompt, writes the
//! transcript, approves anything, or alerts success on its own.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::RecvTimeoutError;
use kage_core::SessionId;
use kage_core::sync::lock;
use kage_plugin::LogLevel;
use kage_plugin::SharedHostLog;
use kage_plugin::typed_input::api::{Capability, Profile};
use kage_plugin::typed_input::extension::dispatch::{Binding, Completion, Dispatcher, Request};
use kage_plugin::typed_input::extension::state::{EventState, Facts, Scope};
use kage_plugin::typed_input::extension::{Prepared, Proposal};

use super::super::{App, SlotSource};
use super::Shell;
use super::reload::StagedReload;
use crate::hostlog::notification_host_log;
use crate::input::{EditorSnapshot, InputState};

/// How long one delivery poll waits for a finished worker. The poll never
/// blocks a frame: the dispatcher budget bounds the wait on its side.
const POLL: Duration = Duration::ZERO;

/// One gesture waiting to be delivered, with the editor state captured
/// when the user pressed the shortcut and the scope captured from the
/// binding at press time.
struct Pending {
    /// The dispatcher work, or `None` when this delivery replays a
    /// proposal held from an earlier raced gesture.
    request: Option<Request>,
    /// The scope the run belongs to, from the press-time binding.
    scope: Scope,
    /// The qualified command the gesture named.
    id: String,
    /// The initiating selection, compared again at delivery.
    snapshot: EditorSnapshot,
}

/// A checked proposal held because the draft raced it, waiting for the
/// user to press the same shortcut again.
struct Held {
    scope: Scope,
    id: String,
}

/// The mounted command host of one native shell app: the dispatcher, the
/// capped event-state store, one attached session's binding and at most
/// one pending gesture. Dropping it cancels outstanding work and joins
/// the workers.
pub(crate) struct Commands {
    dispatcher: Dispatcher,
    state: EventState,
    log: SharedHostLog,
    binding: Option<Binding>,
    session: SessionId,
    runs: u64,
    generation: u64,
    revisions: BTreeMap<String, [u8; 32]>,
    /// The fingerprint of the generation the dispatcher has installed,
    /// as its staged reload hashed it. `None` while the installed
    /// generation was mounted without staging, so the next staged
    /// reload always swaps.
    fingerprint: Option<[u8; 32]>,
    pending: Option<Pending>,
    held: Option<Held>,
}

impl Commands {
    /// Start a host for one session over the checked `packages`. The
    /// dispatcher installs them as the first generation and binds the
    /// session to it.
    ///
    /// # Errors
    ///
    /// Returns the dispatcher's start, install or bind failure.
    pub(super) fn start(
        packages: Vec<Prepared>,
        session: SessionId,
        log: SharedHostLog,
    ) -> Result<Self, String> {
        let mut revisions = BTreeMap::new();
        for package in &packages {
            let registration = package.registration();
            for name in registration.commands.keys() {
                revisions.insert(
                    format!("{}.{}", registration.owner, name),
                    registration.revision,
                );
            }
        }
        let mut dispatcher = Dispatcher::start().map_err(|error| error.to_string())?;
        dispatcher
            .install(packages)
            .map_err(|error| error.code().to_owned())?;
        let binding = dispatcher
            .bind(session)
            .map_err(|error| error.code().to_owned())?;
        Ok(Self {
            dispatcher,
            state: EventState::new(),
            log,
            binding: Some(binding),
            session,
            runs: 0,
            generation: 1,
            revisions,
            fingerprint: None,
            pending: None,
            held: None,
        })
    }

    /// Whether one gesture still waits for delivery.
    #[must_use]
    pub(super) fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Move the attachment to `session`. The previous attachment is
    /// revoked; its outstanding work keeps its slot until drained, and a
    /// stale handle cannot revoke this newer attachment.
    pub(super) fn set_session(&mut self, session: SessionId) {
        if self.session == session {
            return;
        }
        if let Some(old) = self.binding.take() {
            self.dispatcher.revoke(&old);
        }
        match self.dispatcher.bind(session) {
            Ok(binding) => {
                self.binding = Some(binding);
                self.session = session;
            }
            Err(error) => {
                self.notice(
                    LogLevel::Warn,
                    &format!(
                        "this session cannot take over the commands ({})",
                        error.code()
                    ),
                );
            }
        }
    }

    /// Stop the pending gesture. Cancelled work keeps its slot until the
    /// next drain, and never applies or holds a proposal.
    pub(super) fn cancel_pending(&mut self) {
        if let Some(pending) = &self.pending
            && let Some(request) = &pending.request
        {
            self.dispatcher.cancel(request);
        }
    }

    /// Install the next generation of checked packages. The previous
    /// attachment is revoked, its event state retires with its
    /// generation, and the session rebinds to the new generation. An
    /// unstaged install drops the installed fingerprint, so the next
    /// staged reload always swaps.
    ///
    /// # Errors
    ///
    /// Returns the dispatcher's install failure; the attachment is
    /// restored to the generation that stayed installed.
    pub(super) fn install(&mut self, packages: Vec<Prepared>) -> Result<(), String> {
        self.swap(packages)?;
        self.fingerprint = None;
        Ok(())
    }

    /// Install the staged generation. The caller gates on the
    /// fingerprint, so a changed fingerprint is the only path into
    /// this swap, which keeps today's discipline: revoke the old
    /// attachment, install, and on failure restore the previous
    /// attachment.
    ///
    /// # Errors
    ///
    /// Returns the dispatcher's install failure; the attachment is
    /// restored to the generation that stayed installed.
    pub(super) fn install_staged(&mut self, staged: StagedReload) -> Result<(), String> {
        let fingerprint = staged.fingerprint();
        let (_, packages) = staged.into_parts();
        self.swap(packages)?;
        self.fingerprint = Some(fingerprint);
        Ok(())
    }

    /// Whether the installed generation was mounted from a staging with
    /// this exact fingerprint.
    #[must_use]
    pub(super) fn is_installed(&self, fingerprint: [u8; 32]) -> bool {
        self.fingerprint == Some(fingerprint)
    }

    /// Record that the checked inputs equal the running generation.
    pub(super) fn identical_notice(&self) {
        self.notice(
            LogLevel::Info,
            "the checked settings, theme and packages are unchanged; nothing was reloaded",
        );
    }

    /// Revoke, install and rebind. On an install failure the previous
    /// attachment is restored and the dispatcher's refusal code
    /// returned, so the old generation keeps running.
    fn swap(&mut self, packages: Vec<Prepared>) -> Result<(), String> {
        let mut revisions = BTreeMap::new();
        for package in &packages {
            let registration = package.registration();
            for name in registration.commands.keys() {
                revisions.insert(
                    format!("{}.{}", registration.owner, name),
                    registration.revision,
                );
            }
        }
        if let Some(old) = self.binding.take() {
            self.dispatcher.revoke(&old);
        }
        if let Err(error) = self.dispatcher.install(packages) {
            let code = error.code();
            if let Ok(binding) = self.dispatcher.bind(self.session) {
                self.binding = Some(binding);
            }
            return Err(code.to_owned());
        }
        self.revisions = revisions;
        self.generation = self.generation.wrapping_add(1);
        self.state.retire(self.generation - 1);
        self.held = None;
        match self.dispatcher.bind(self.session) {
            Ok(binding) => self.binding = Some(binding),
            Err(error) => {
                self.notice(
                    LogLevel::Warn,
                    &format!(
                        "this session cannot take over the commands ({})",
                        error.code()
                    ),
                );
            }
        }
        Ok(())
    }

    /// Offer one gesture. The editor state is captured first, the offer
    /// never waits for a worker, and every refusal is a notice with no
    /// command input in it.
    fn run(&mut self, id: &str, revision: [u8; 32], input: &mut InputState) {
        if self.pending.is_some() {
            self.refuse("dispatch-busy");
            return;
        }
        let Some((owner, _)) = id.split_once('.') else {
            self.notice(
                LogLevel::Warn,
                "that shortcut does not name a package command",
            );
            return;
        };
        if self
            .revisions
            .get(id)
            .is_none_or(|captured| *captured != revision)
        {
            self.notice(
                LogLevel::Warn,
                "the package changed since the shortcut was bound; reload the shell",
            );
            return;
        }
        // A proposal this command raced earlier applies on this repeat
        // gesture instead of running the handler again.
        let recall = self.held.as_ref().is_some_and(|held| {
            held.id == id
                && held.scope.session == self.session
                && held.scope.generation == self.generation
        });
        let snapshot = input.snapshot_editor();
        let scope = Scope::new(
            owner,
            Profile::ExtensionV1,
            self.binding.as_ref().map_or(self.session, Binding::session),
            self.runs,
            self.generation,
        );
        let pending = if recall {
            let held = self.held.take().expect("checked above");
            Pending {
                request: None,
                scope: held.scope,
                id: held.id,
                snapshot,
            }
        } else {
            let Some(binding) = &self.binding else {
                self.notice(
                    LogLevel::Warn,
                    "this command is unavailable for the current session",
                );
                return;
            };
            let text = input.text().to_owned();
            match self.dispatcher.user_command(binding, id, &text) {
                Ok(request) => Pending {
                    request: Some(request),
                    scope,
                    id: id.to_owned(),
                    snapshot,
                },
                Err(error) => {
                    self.refuse(error.code());
                    return;
                }
            }
        };
        self.pending = Some(pending);
    }

    /// Drain finished work without blocking. Returns whether anything
    /// visible changed, so the caller repaints. Held proposals replayed
    /// by a gesture deliver here too, under the same unchanged-selection
    /// discipline as dispatcher work.
    fn tick(&mut self, input: &mut InputState) -> bool {
        let mut changed = self.deliver_held(input);
        while self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.request.is_some())
        {
            match self.dispatcher.wait(POLL) {
                Ok(completion) => changed |= self.complete(completion, input),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        changed
    }

    /// Deliver the held proposal a repeat gesture queued, if one waits.
    fn deliver_held(&mut self, input: &mut InputState) -> bool {
        let replaying = self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.request.is_none());
        if !replaying {
            return false;
        }
        let pending = self.pending.take().expect("checked above");
        let Some(proposal) = self.state.take_held(&pending.scope) else {
            self.held = None;
            self.notice(
                LogLevel::Warn,
                "the held proposal expired; run the command again",
            );
            return true;
        };
        self.apply(pending, std::slice::from_ref(&proposal), input)
    }

    /// Handle one finished validation pass. The whole batch is validated
    /// before anything is delivered, and the delivery itself rechecks the
    /// binding, grants and deadline.
    fn complete(&mut self, completion: Completion, input: &mut InputState) -> bool {
        let current = self.pending.as_ref().is_some_and(|pending| {
            pending
                .request
                .as_ref()
                .is_some_and(|request| request.same(&completion.request))
        });
        if !current {
            return false;
        }
        let pending = self.pending.take().expect("checked above");
        if let Err(error) = completion.result {
            if let Some((level, message)) = failure(error.code()) {
                self.notice(level, message);
            }
            return false;
        }
        let mut batch = Vec::new();
        let delivered = self
            .dispatcher
            .deliver(&completion.request, |_, proposals| {
                batch = proposals.to_vec();
            });
        match delivered {
            Ok(()) => self.apply(pending, &batch, input),
            Err(error) => {
                self.refuse(error.code());
                false
            }
        }
    }

    /// Apply one delivered batch. A command proposes at most one draft
    /// insertion, and it lands at the gesture cursor only when the
    /// initiating selection is unchanged; otherwise the raced draft stays
    /// exactly as the user left it and the proposal is held for recovery.
    fn apply(&mut self, pending: Pending, batch: &[Proposal], input: &mut InputState) -> bool {
        let Some(proposal) = batch.iter().find(|p| p.kind == Capability::DraftInsert) else {
            return false;
        };
        // A replay applies an already finished run: the run count and
        // the facts recorded at delivery stay untouched.
        if pending.request.is_some() {
            self.runs = self.runs.saturating_add(1);
            self.state.record(pending.scope.clone(), Facts::default());
        }
        if !pending.snapshot.same_selection(&input.snapshot_editor()) {
            self.state.hold(pending.scope.clone(), proposal.clone());
            self.held = Some(Held {
                scope: pending.scope,
                id: pending.id,
            });
            self.notice(
                LogLevel::Info,
                "the draft changed while the command ran; press its shortcut again to apply the held proposal",
            );
            return true;
        }
        let cursor = pending.snapshot.cursor();
        input.splice(cursor, cursor, &proposal.text);
        true
    }

    /// Turn a refusal code into one notice. Codes are static; no command
    /// input or proposal text ever reaches a notice.
    fn refuse(&mut self, code: &str) {
        let (level, message) = match code {
            "dispatch-busy" => (
                LogLevel::Warn,
                "the previous proposal is still being checked; try again shortly",
            ),
            "dispatch-full" | "dispatch-worker" => (
                LogLevel::Warn,
                "the command workers are busy; try again shortly",
            ),
            "dispatch-expired" => (
                LogLevel::Warn,
                "the shortcut expired before the command started; press it again",
            ),
            "dispatch-revoked" | "dispatch-command" | "dispatch-owner-limit" => (
                LogLevel::Warn,
                "this command is unavailable for the current session",
            ),
            "preview-input-limit" => (
                LogLevel::Warn,
                "the draft is longer than this command accepts",
            ),
            _ => (LogLevel::Error, "the command could not start"),
        };
        self.notice(level, message);
    }

    /// Record one notice. Warnings and errors keep their severity in the
    /// notification history; nothing here touches the transcript.
    fn notice(&self, level: LogLevel, message: &str) {
        lock(&self.log).notify_level(level, message);
    }
}

/// Map a worker failure code to its notice, or `None` for the outcomes a
/// cancellation or replacement explains on its own.
fn failure(code: &str) -> Option<(LogLevel, &'static str)> {
    match code {
        "preview-cancelled" | "dispatch-revoked" | "dispatch-stale" => None,
        "preview-deadline" => Some((
            LogLevel::Warn,
            "the command ran out of time and was stopped",
        )),
        _ => Some((LogLevel::Error, "the command failed to finish")),
    }
}

impl App {
    /// Mount the scoped-command host of a native shell app over the
    /// checked `packages` for `session`. Notices reach the app's
    /// notification history through the shared host log.
    ///
    /// # Errors
    ///
    /// Returns the dispatcher's start, install or bind failure.
    pub fn mount_commands(
        &mut self,
        packages: Vec<Prepared>,
        session: SessionId,
    ) -> Result<(), String> {
        let Some(toasts) = self.toasts.clone() else {
            return Err("no notification history".into());
        };
        self.extensions = Some(Commands::start(
            packages,
            session,
            notification_host_log(toasts),
        )?);
        Ok(())
    }

    /// Attach the scoped commands to another session. The previous
    /// attachment is revoked and its outstanding work never applies.
    pub fn switch_extension_session(&mut self, session: SessionId) {
        if let Some(commands) = self.extensions.as_mut() {
            commands.set_session(session);
        }
    }

    /// Stop the pending scoped command. Cancelled work keeps its slot
    /// until the next drain.
    pub fn cancel_extension_command(&mut self) {
        if let Some(commands) = self.extensions.as_mut() {
            commands.cancel_pending();
        }
    }

    /// Install the next generation of checked extension packages. The
    /// previous attachment is revoked, its event state retires with its
    /// generation, and the session rebinds.
    ///
    /// # Errors
    ///
    /// Returns the dispatcher's install failure; the attachment stays
    /// with the generation that remains installed.
    pub fn reload_extension_commands(&mut self, packages: Vec<Prepared>) -> Result<(), String> {
        match self.extensions.as_mut() {
            Some(commands) => commands.install(packages),
            None => Err("no scoped commands are mounted".into()),
        }
    }

    /// Swap the whole native shell to a staged reload. An identical
    /// fingerprint performs no swap and reports through the
    /// notification history; a changed fingerprint is the only path
    /// into the swap. The staged shell is applied only after the
    /// dispatcher accepted the staged packages; the build itself runs
    /// before the swap, so a failed build refuses before anything
    /// changes and a refused install leaves the keymap, slots, options
    /// and highlights of the running shell intact. Returns whether the
    /// shell changed.
    ///
    /// # Errors
    ///
    /// Returns the dispatcher's install failure or the staged shell's
    /// build failure.
    pub fn reload_native_shell(&mut self, staged: StagedReload) -> Result<bool, String> {
        let Some(commands) = self.extensions.as_mut() else {
            return Err("no scoped commands are mounted".into());
        };
        if commands.is_installed(staged.fingerprint()) {
            commands.identical_notice();
            return Ok(false);
        }
        let shell = staged.build_shell()?;
        commands.install_staged(staged)?;
        self.apply_shell(shell);
        Ok(true)
    }

    /// Move the running app onto `shell`: keymap, options, palette,
    /// retained slots. The draft and pending-approval state of the
    /// editor keep their text; only completed shortcut sequences are
    /// dropped because the keymap they were resolving against is gone.
    fn apply_shell(&mut self, shell: Shell) {
        self.set_keymap(Arc::new(Mutex::new(shell.keys)));
        self.set_options(shell.options, None);
        self.set_highlights(Arc::new(Mutex::new(shell.highlights)));
        self.slots = match self.slots.take() {
            Some(SlotSource::Retained { ui, .. }) => Some(SlotSource::Retained {
                specs: Box::new(shell.slots),
                ui,
            }),
            other => other,
        };
        self.invalidate_draft_bindings();
        self.theme_names_cache = None;
    }

    /// Run one checked extension command behind a user gesture. Without
    /// a mounted command host the shortcut stays refused, exactly as
    /// before this path existed.
    pub(crate) fn run_extension_command(&mut self, id: &str, revision: [u8; 32]) {
        let Some(commands) = self.extensions.as_mut() else {
            self.push_error("Extension commands are unavailable in this session.");
            return;
        };
        commands.run(id, revision, &mut self.input);
    }

    /// Deliver finished scoped commands outside any paint. Returns
    /// whether anything visible changed.
    pub(crate) fn tick_commands(&mut self) -> bool {
        match self.extensions.as_mut() {
            Some(commands) => commands.tick(&mut self.input),
            None => false,
        }
    }

    /// Whether a scoped command still waits for delivery.
    pub(crate) fn extension_pending(&self) -> bool {
        self.extensions.as_ref().is_some_and(Commands::pending)
    }
}

#[cfg(test)]
mod tests;
