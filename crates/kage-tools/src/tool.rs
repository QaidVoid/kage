//! [`Tool`] trait and per-call execution context.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kage_core::fsutil::{Over, expand_tilde};
use kage_core::permissions::PermissionAction;
use kage_core::permissions::paths::PathRules;
use kage_core::{
    CancelFlag, Keep, Message, OutputLimits, Risk, ToolCallId, ToolOutput, ToolUpdate,
};

use crate::ToolError;
use crate::path::{is_sensitive, resolve_reachable, resolve_under};

/// Runs the tools another tool calls.
pub trait ToolCaller: Send + Sync + std::fmt::Debug {
    /// Run the tool `name` with `input` in `cx`, once the permission
    /// rules allow it. A refusal is an output with `is_error` set.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Other`] when there is no such tool, and the
    /// errors of the tool.
    fn call(
        &self,
        name: &str,
        input: serde_json::Value,
        cx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError>;
}

/// Sink the dispatcher hands to a [`ToolContext`] so a long-running tool
/// can stream progress without blocking on the loop's emit closure.
///
/// Implementations must be `Send + Sync` because parallel dispatch hands
/// the same sink to multiple worker threads. The loop's built-in sink
/// translates each call into a [`kage_core::LoopEvent::ToolUpdate`].
pub trait ProgressSink: Send + Sync {
    /// Report one progress payload to the dispatcher.
    fn emit(&self, update: ToolUpdate);
}

/// Per-tool override for dispatch ordering.
///
/// The loop runs a batch of tool calls in parallel when its
/// `parallel_tools` flag is set and no tool in the batch returns
/// [`ExecMode::Sequential`], so two such tools never race for a shared
/// resource (e.g. the user's terminal in `bash`). A batch in which every
/// tool returns [`ExecMode::Parallel`] runs in parallel even when the
/// flag is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecMode {
    /// Run sequentially regardless of the loop-wide parallel flag.
    Sequential,
    /// Safe to run alongside other calls. A batch made only of such calls
    /// runs in parallel regardless of the loop-wide parallel flag. In a
    /// mixed batch this has the same effect as returning `None`.
    Parallel,
}

/// One tool the agent can invoke.
///
/// Implementations are synchronous, `Send + Sync`, and `Debug` so they can
/// live inside `Arc<dyn Tool>` registry entries. They build a JSON Schema
/// describing their input via [`Tool::schema`] (typically derived through
/// `schemars` on a strongly-typed input struct), declare a coarse risk
/// classification, and run blocking work inside [`Tool::execute`].
pub trait Tool: Send + Sync + std::fmt::Debug {
    /// Stable name. Lowercase `snake_case`, matches what the model invokes.
    fn name(&self) -> &str;

    /// Short, model-readable description. Shown to the model verbatim.
    fn description(&self) -> &str;

    /// JSON Schema describing the tool's input shape.
    fn schema(&self) -> serde_json::Value;

    /// Coarse risk classification used by hosts to gate permission prompts.
    fn risk(&self) -> Risk;

    /// Override the loop's parallel-vs-sequential dispatch decision.
    ///
    /// Returning `Some(ExecMode::Sequential)` forces any batch that
    /// includes this tool to run sequentially, even when the loop's
    /// `parallel_tools` flag is set. Use this for tools that own a
    /// non-shareable resource (the user's terminal, a global lock).
    /// Returning `Some(ExecMode::Parallel)` lets a batch made only of such
    /// tools run in parallel even when the flag is off. Use this for tools
    /// that mostly wait and share nothing (a delegated agent).
    /// Default `None` means "follow the loop config."
    fn execution_mode(&self) -> Option<ExecMode> {
        None
    }

    /// Whether a call must be the only tool call in its message. The
    /// loop errors such a call when the batch holds anything else
    /// instead of running it beside other calls. Use this for a tool
    /// that blocks until a whole fleet of children settles. Default
    /// `false`.
    fn runs_alone(&self) -> bool {
        false
    }

    /// Which part of a result stays when it is too long for the
    /// conversation. Return [`Keep::End`] for a tool whose last lines say
    /// how it went, as those of a command do. The default keeps more of the
    /// start.
    fn keeps(&self) -> Keep {
        Keep::Start
    }

    /// Run the tool, returning either a structured output or a typed error.
    ///
    /// User-visible failures (file missing, command exited non-zero, etc.)
    /// should be reported by returning `Ok(ToolOutput { is_error: true, .. })`.
    /// Reserve [`ToolError`] for issues the loop needs to surface differently.
    fn execute(
        &self,
        input: serde_json::Value,
        cx: &ToolContext<'_>,
    ) -> Result<ToolOutput, ToolError>;
}

/// Per-call execution context handed to [`Tool::execute`].
///
/// Carries the working directory the tool must respect, a cancellation flag
/// the tool should poll at safe points for long-running work, an optional
/// [`ProgressSink`] long-running tools call to stream progress, the
/// path-confinement flag that keeps [`ToolContext::resolve_path`] under
/// the workdir, the id of the call being served when
/// the dispatcher knows it, and the conversation so far when the
/// dispatcher hands it over.
#[derive(Clone)]
pub struct ToolContext<'a> {
    workdir: &'a Path,
    cancel: &'a CancelFlag,
    progress: Option<Arc<dyn ProgressSink>>,
    confine: bool,
    call_id: Option<&'a ToolCallId>,
    history: &'a [Arc<Message>],
    env: kage_core::environment::Environment,
    session: Option<kage_core::SessionId>,
    caller: Option<Arc<dyn ToolCaller>>,
    read_rules: Option<Arc<PathRules>>,
    limits: OutputLimits,
    output_dir: Option<&'a Path>,
}

impl std::fmt::Debug for ToolContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolContext")
            .field("workdir", &self.workdir)
            .field("has_progress", &self.progress.is_some())
            .field("confine", &self.confine)
            .field("call_id", &self.call_id)
            .field("history", &self.history.len())
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl<'a> ToolContext<'a> {
    /// Construct a context with no progress sink, no path confinement,
    /// no call id and no history.
    #[must_use]
    pub fn new(workdir: &'a Path, cancel: &'a CancelFlag) -> Self {
        Self {
            workdir,
            cancel,
            progress: None,
            confine: false,
            call_id: None,
            history: &[],
            env: kage_core::environment::Environment::inherit(),
            session: None,
            caller: None,
            read_rules: None,
            limits: OutputLimits::default(),
            output_dir: None,
        }
    }

    /// Say how much text one result may put into the conversation, and the
    /// folder that keeps the whole text of longer ones, if there is one.
    #[must_use]
    pub fn with_output(mut self, limits: OutputLimits, dir: Option<&'a Path>) -> Self {
        self.limits = limits;
        self.output_dir = dir;
        self
    }

    /// The most text a result may put into the conversation. What is longer
    /// is cut after the call, so a tool that can answer in parts keeps each
    /// part within it.
    #[must_use]
    pub fn output_limits(&self) -> OutputLimits {
        self.limits
    }

    /// The folder that keeps the whole text of results that were too long,
    /// `None` outside a recorded session.
    #[must_use]
    pub fn output_dir(&self) -> Option<&Path> {
        self.output_dir
    }

    /// Keep the tool from the files `rules`, the `permissions.read` of the
    /// user, protect.
    #[must_use]
    pub fn with_read_rules(mut self, rules: &BTreeMap<String, PermissionAction>) -> Self {
        let rules = PathRules::new(rules, self.workdir);
        self.read_rules = (!rules.is_empty()).then(|| Arc::new(rules));
        self
    }

    /// Whether a search of `root` must leave out a path below it: one that
    /// may not be read, or one that asks first when the search as a whole
    /// did not have to.
    pub(crate) fn hidden_in(&self, root: &Path) -> impl Fn(&Path) -> bool {
        let rules = self.read_rules.clone();
        let asked = |action| action == Some(PermissionAction::Ask);
        let approved = rules.as_ref().is_some_and(|rules| asked(rules.judge(root)));
        let real = root.canonicalize().unwrap_or_else(|_| root.to_owned());
        let root = root.to_owned();
        move |path| {
            let Some(rules) = &rules else {
                return false;
            };
            let below = path.strip_prefix(&root).unwrap_or(path);
            let action = rules.action(&real.join(below));
            action == Some(PermissionAction::Deny) || (asked(action) && !approved)
        }
    }

    /// Let the tool call other tools through `caller`.
    #[must_use]
    pub fn with_caller(mut self, caller: Option<Arc<dyn ToolCaller>>) -> Self {
        self.caller = caller;
        self
    }

    /// Call the tool `name` for this one, under the same permission
    /// rules as a call of the model. The called tool cannot call others.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Other`] when this tool may not call `name`,
    /// and the errors of that tool.
    pub fn call_tool(&self, name: &str, input: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let Some(caller) = &self.caller else {
            return Err(ToolError::Other(
                "this tool cannot call other tools here".to_owned(),
            ));
        };
        caller.call(name, input, &self.clone().with_caller(None))
    }

    /// Start the processes a tool runs with `env` instead of this process's
    /// own environment.
    #[must_use]
    pub fn with_env(mut self, env: kage_core::environment::Environment) -> Self {
        self.env = env;
        self
    }

    /// Name the session the call runs in.
    #[must_use]
    pub fn with_session(mut self, session: Option<kage_core::SessionId>) -> Self {
        self.session = session;
        self
    }

    /// The session the call runs in, `None` outside one.
    #[must_use]
    pub fn session(&self) -> Option<kage_core::SessionId> {
        self.session
    }

    /// The environment processes a tool runs start with.
    #[must_use]
    pub fn env(&self) -> &kage_core::environment::Environment {
        &self.env
    }

    /// Name the tool call this context serves, so [`Self::call_id`]
    /// returns it.
    #[must_use]
    pub fn with_call_id(mut self, id: &'a ToolCallId) -> Self {
        self.call_id = Some(id);
        self
    }

    /// Hand over the conversation so far, so a tool can read what it
    /// holds, such as the images in it.
    #[must_use]
    pub fn with_history(mut self, history: &'a [Arc<Message>]) -> Self {
        self.history = history;
        self
    }

    /// Attach a progress sink so [`Self::update`] can emit mid-execution
    /// progress events. Without this the method is a no-op.
    #[must_use]
    pub fn with_progress(mut self, sink: Arc<dyn ProgressSink>) -> Self {
        self.progress = Some(sink);
        self
    }

    /// Switch [`Self::resolve_path`] to escape-checked resolution so
    /// every path the tool touches stays under the workdir. Off by
    /// default, where an absolute or `~` path reaches outside it.
    #[must_use]
    pub fn with_confine(mut self) -> Self {
        self.confine = true;
        self
    }

    /// The directory tools must scope all filesystem operations under.
    #[must_use]
    pub fn workdir(&self) -> &Path {
        self.workdir
    }

    /// Whether the caller requested path confinement.
    #[must_use]
    pub fn is_confined(&self) -> bool {
        self.confine
    }

    /// The id of the tool call this context serves. The loop always sets
    /// it. `None` when a caller built the context without one.
    #[must_use]
    pub fn call_id(&self) -> Option<&ToolCallId> {
        self.call_id
    }

    /// The conversation so far, oldest first. Empty when the caller
    /// handed none over.
    #[must_use]
    pub fn history(&self) -> &[Arc<Message>] {
        self.history
    }

    /// Resolve `candidate` against the context workdir. Unconfined
    /// contexts use [`crate::path::resolve_reachable`], which reaches
    /// outside only through an absolute or `~` path; confined ones use
    /// [`crate::path::resolve_under`], which rejects `..` traversals,
    /// outside absolute paths, and escaping symlinks with
    /// [`ToolError::Path`].
    ///
    /// # Errors
    ///
    /// Whatever the selected resolution entry point returns.
    pub fn resolve_path(&self, candidate: &Path) -> Result<PathBuf, ToolError> {
        if self.confine {
            resolve_under(self.workdir, candidate)
        } else {
            resolve_reachable(self.workdir, candidate)
        }
    }

    /// Resolve a path the tool only reads, as [`Self::resolve_path`] does.
    /// A confined context also reaches the whole outputs of its own session,
    /// by the absolute path that the note at a cut names.
    ///
    /// # Errors
    ///
    /// Whatever [`Self::resolve_path`] returns.
    pub fn resolve_to_read(&self, candidate: &Path) -> Result<PathBuf, ToolError> {
        let resolved = self.resolve_path(candidate);
        match self.output_dir {
            Some(dir) if resolved.is_err() && expand_tilde(candidate).is_absolute() => {
                resolve_under(dir, candidate).or(resolved)
            }
            _ => resolved,
        }
    }

    /// Resolve a file the tool writes, as [`Self::resolve_path`] does,
    /// refusing one that holds secrets (see [`crate::path::is_sensitive`])
    /// by its own name or, through a symlink, by its target's, and one the
    /// user's `permissions.read` denies.
    ///
    /// # Errors
    ///
    /// Whatever [`Self::resolve_path`] returns, or [`ToolError::Path`]
    /// for a sensitive or denied file.
    pub fn resolve_file(&self, candidate: &Path) -> Result<PathBuf, ToolError> {
        self.admit_file(candidate, self.resolve_path(candidate)?)
    }

    /// Resolve a file the tool only reads, as [`Self::resolve_to_read`]
    /// does, refusing what [`Self::resolve_file`] refuses.
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_file`].
    pub fn resolve_file_to_read(&self, candidate: &Path) -> Result<PathBuf, ToolError> {
        self.admit_file(candidate, self.resolve_to_read(candidate)?)
    }

    fn admit_file(&self, candidate: &Path, resolved: PathBuf) -> Result<PathBuf, ToolError> {
        if is_sensitive(candidate) || is_sensitive(&resolved) {
            return Err(ToolError::Path {
                path: candidate.to_owned(),
                reason: "holds secrets (an env file, a private key or credentials), so file \
                         tools do not open it"
                    .to_owned(),
            });
        }
        let denied =
            |rules: &Arc<PathRules>| rules.judge(candidate) == Some(PermissionAction::Deny);
        if self.read_rules.as_ref().is_some_and(denied) {
            return Err(ToolError::Path {
                path: candidate.to_owned(),
                reason: "permissions.read denies it".to_owned(),
            });
        }
        Ok(resolved)
    }

    /// Open a path that [`Self::resolve_path`] or [`Self::resolve_to_read`]
    /// returned.
    ///
    /// Confined contexts anchor the open beneath the workdir, or beneath the
    /// folder of whole outputs for a file there, so an ancestor replaced
    /// after resolution cannot redirect the read outside it. Unconfined
    /// contexts open the path normally.
    ///
    /// # Errors
    ///
    /// The filesystem error from opening the path.
    pub fn open_file(&self, path: &Path) -> Result<std::fs::File, ToolError> {
        let opened = if self.confine {
            let holds = |dir: &&Path| dir.canonicalize().is_ok_and(|dir| path.starts_with(dir));
            let root = self.output_dir.filter(holds).unwrap_or(self.workdir);
            crate::path::open_confined(root, path)
        } else {
            std::fs::File::open(path)
        };
        opened.map_err(ToolError::io_at("read", path))
    }

    /// Atomically write a path that [`Self::resolve_path`] returned,
    /// replacing only what `over` allows.
    ///
    /// Confined contexts create the temporary file and rename it through
    /// an anchored parent directory, so a workspace ancestor replaced
    /// after resolution cannot redirect the write outside it.
    ///
    /// # Errors
    ///
    /// The filesystem error from writing or renaming the file, a refusal
    /// when `content` would put the mask of a key in its place, or a refusal
    /// of `over`. A file that [`Over::Nothing`] finds is a [`ToolError::Io`]
    /// of the kind [`ErrorKind::AlreadyExists`].
    pub fn write_file_atomic(
        &self,
        path: &Path,
        content: &[u8],
        over: Over<'_>,
    ) -> Result<(), ToolError> {
        if kage_core::secrets::loses_key(content, || std::fs::read(path).unwrap_or_default()) {
            return Err(ToolError::Other(format!(
                "{} holds a key that you see as \"{}\", and this would overwrite it. Edit only the parts around it",
                path.display(),
                kage_core::secrets::MASK
            )));
        }
        let written = if self.confine {
            crate::path::atomic_write_confined(self.workdir, path, content, over)
        } else {
            kage_core::fsutil::atomic_write_over(path, content, over)
        };
        written.map_err(|err| match err.kind() {
            ErrorKind::AlreadyExists => ToolError::Io(err),
            _ => ToolError::io_at("write", path)(err),
        })
    }

    /// Whether the caller has requested cancellation.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Return the cancellation flag, for tools that need to clone or share it.
    #[must_use]
    pub fn cancel_flag(&self) -> &CancelFlag {
        self.cancel
    }

    /// The attached progress sink, for a tool whose progress arrives on
    /// another thread that cannot borrow this context. `None` when no
    /// sink is attached.
    #[must_use]
    pub fn progress_sink(&self) -> Option<Arc<dyn ProgressSink>> {
        self.progress.clone()
    }

    /// Report mid-execution progress to the host. Long-running tools call
    /// this with structured progress (e.g. `12/45 crates compiled`); the
    /// dispatcher wraps each call in a `LoopEvent::ToolUpdate`. Without an
    /// attached sink this is a no-op so unit tests do not need to wire one.
    pub fn update(&self, update: ToolUpdate) {
        if let Some(sink) = &self.progress {
            sink.emit(update);
        }
    }
}

/// Run `work` on a helper thread and return its result, or
/// [`ToolError::Cancelled`] as soon as `cx` reports cancellation.
///
/// The helper thread is not joined. A cancelled operation keeps running in
/// the background until it finishes or its own timeout expires, so the
/// caller stops waiting at once instead of blocking on a network read that
/// has not returned.
pub(crate) fn run_cancellable<T, F>(cx: &ToolContext<'_>, work: F) -> Result<T, ToolError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ToolError> + Send + 'static,
{
    if cx.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let watch = cx.cancel_flag().watch();
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::Builder::new()
        .name("kage-tool-io".to_owned())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .map_err(ToolError::Io)?;
    crossbeam_channel::select! {
        recv(rx) -> result => {
            result.map_err(|_| ToolError::Other("tool worker stopped".to_owned()))?
        }
        recv(watch.receiver()) -> _ => Err(ToolError::Cancelled),
    }
}
