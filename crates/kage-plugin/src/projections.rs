//! Projections: how a package draws blocks of its own kind.
//!
//! A package declares one projection per block kind in its descriptor
//! and one `projection` entry block naming the handler. The handler is
//! a pure function from the block's serialized payload JSON to a JSON
//! wrapper of width-keyed display-body variants
//! (`{"version": 1, "variants": [{"min_width": Int, "folded": Bool,
//! "body": <body record>}], "remove": Bool}`), decoded with the
//! display contract's record codec in [`kage_core::display`]. A
//! projection reads block text, so declaring one needs the `context`
//! capability, and the grant is re-checked at every evaluation.
//!
//! Output is retained,
//! keyed by the serialized payload, a busy worker records a missed
//! render and answers nothing, and the repayment raises the repaid
//! flag the live host wiring reads to paint again; until that wiring
//! ships, convergence is the next paint's re-render. A fault (a raise, a
//! timeout, a wrong version, an undecodable body) is remembered as a
//! failure, which the client paints as the built-in body plus one
//! visible marker line naming the package: never a panic, never a
//! silent blank. Nothing here runs during paint: paint reads retained
//! output and picks a variant by width and fold state.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use kage_core::display::{Details, VERSION};
use kage_core::sync::lock;
use serde_json::Value;

use crate::registry::Provenance;
use crate::typed_input::extension::Prepared;

/// How long a first paint waits for a projection before it draws
/// without it.
const COLD_WAIT: Duration = Duration::from_millis(50);

/// Longest one projection may run.
pub const EVALUATION_BUDGET: Duration = Duration::from_millis(250);

/// The longest payload a projection receives. A block with more draws
/// with its built-in body.
pub const PAYLOAD_BYTES: usize = 1024 * 1024;

/// The longest frame a projection returns.
pub const FRAME_BYTES: usize = 1024 * 1024;

/// One projection declaration of a package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionDecl {
    /// The block kind the projection paints.
    pub kind: String,
    /// The checked module address the projection runs at. Present
    /// exactly when the declaration is not a removal.
    pub handler: Option<String>,
    /// Whether every evaluation is keyed to the exact terminal width
    /// instead of the widest fitting variant.
    pub exact_width: bool,
    /// Whether the declaration removes an earlier projection of this
    /// kind.
    pub remove: bool,
}

impl ProjectionDecl {
    /// A removal of the projection `owner.kind`.
    #[must_use]
    pub fn removal(kind: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            handler: None,
            exact_width: false,
            remove: true,
        }
    }
}

/// The projection declarations of one package: one layer, applied in
/// load order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectionDeclarations {
    /// Package owner the ids are qualified with.
    pub owner: String,
    /// Projection declarations, in declaration order.
    pub kinds: Vec<ProjectionDecl>,
}

/// Why a package failed to check against the projection declarations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectionCheckError {
    /// The declaration names the empty block kind.
    EmptyKind {
        /// The package that declares it.
        owner: String,
    },
    /// Two declarations of one layer claim one kind.
    DuplicateKind {
        /// The contested kind.
        kind: String,
        /// The package that owns both declarations.
        owner: String,
    },
    /// A non-removal declaration carries no checked handler address.
    HandlerMissing {
        /// The rejected kind.
        kind: String,
        /// The package that declares it.
        owner: String,
    },
    /// Two removals of one kind inside one layer.
    DuplicateRemoval {
        /// The kind both removals name.
        kind: String,
        /// The package that declares both removals.
        owner: String,
    },
    /// A removal names a kind nothing declares.
    RemoveMissing {
        /// The kind the removal asks for.
        kind: String,
    },
}

impl std::fmt::Display for ProjectionCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyKind { owner } => {
                write!(f, "package {owner} declares a projection of the empty kind")
            }
            Self::DuplicateKind { kind, owner } => write!(
                f,
                "package {owner} declares the projection of {kind:?} twice in one layer"
            ),
            Self::HandlerMissing { kind, owner } => {
                write!(f, "projection {owner}.{kind} declares no handler address")
            }
            Self::DuplicateRemoval { kind, owner } => write!(
                f,
                "package {owner} removes the projection of {kind:?} twice in one layer"
            ),
            Self::RemoveMissing { kind } => write!(
                f,
                "the removal of the projection of {kind:?} names no declared projection"
            ),
        }
    }
}

impl std::error::Error for ProjectionCheckError {}

impl ProjectionDeclarations {
    /// Check every declaration structurally: no empty kind, no kind
    /// claimed twice, every addition carries a handler and no kind is
    /// removed twice. The layered registry re-checks removals against
    /// the state it merges into.
    ///
    /// # Errors
    ///
    /// Returns the first failing declaration.
    pub fn check(&self) -> Result<(), ProjectionCheckError> {
        let mut declared: Vec<&str> = Vec::new();
        let mut removed: Vec<&str> = Vec::new();
        for decl in &self.kinds {
            if decl.kind.is_empty() {
                return Err(ProjectionCheckError::EmptyKind {
                    owner: self.owner.clone(),
                });
            }
            if decl.remove {
                if removed.contains(&decl.kind.as_str()) {
                    return Err(ProjectionCheckError::DuplicateRemoval {
                        kind: decl.kind.clone(),
                        owner: self.owner.clone(),
                    });
                }
                if declared.contains(&decl.kind.as_str()) {
                    return Err(ProjectionCheckError::DuplicateKind {
                        kind: decl.kind.clone(),
                        owner: self.owner.clone(),
                    });
                }
                removed.push(&decl.kind);
                continue;
            }
            if declared.contains(&decl.kind.as_str()) || removed.contains(&decl.kind.as_str()) {
                return Err(ProjectionCheckError::DuplicateKind {
                    kind: decl.kind.clone(),
                    owner: self.owner.clone(),
                });
            }
            declared.push(&decl.kind);
            if decl.handler.is_none() {
                return Err(ProjectionCheckError::HandlerMissing {
                    kind: decl.kind.clone(),
                    owner: self.owner.clone(),
                });
            }
        }
        Ok(())
    }
}

/// One projection in the merged registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectionEntry {
    /// Qualified id, `owner.kind`.
    pub id: String,
    /// The block kind the projection paints.
    pub kind: String,
    /// The checked module address the projection runs at.
    pub handler: String,
    /// Whether every evaluation is keyed to the exact terminal width.
    pub exact_width: bool,
    /// Load position: the order the merge assigned the entry in.
    pub order: u64,
    /// Where the entry came from.
    pub provenance: Provenance,
}

/// The merged projection registry. The built-in layer sits at layer
/// zero and every package takes the next layer in load order, over the
/// same provenance and sweep discipline as the hook registry. There is
/// no built-in projection layer today, so an empty registry starts
/// every host.
#[derive(Clone, Debug, Default)]
pub struct ProjectionRegistry {
    kinds: BTreeMap<String, ProjectionEntry>,
    order: u64,
}

/// Shared handle to the projection registry a host holds.
pub type SharedProjectionRegistry = Arc<std::sync::Mutex<ProjectionRegistry>>;

/// Construct an empty shared projection registry.
#[must_use]
pub fn shared_projection_registry() -> SharedProjectionRegistry {
    Arc::default()
}

impl ProjectionRegistry {
    /// The projection of `kind`, when one is merged.
    #[must_use]
    pub fn entry(&self, kind: &str) -> Option<&ProjectionEntry> {
        self.kinds.get(kind)
    }

    /// How many kinds are projected.
    #[must_use]
    pub fn count(&self) -> usize {
        self.kinds.len()
    }

    /// Every entry, in load order.
    #[must_use]
    pub fn in_load_order(&self) -> Vec<&ProjectionEntry> {
        let mut out: Vec<&ProjectionEntry> = self.kinds.values().collect();
        out.sort_unstable_by_key(|entry| entry.order);
        out
    }

    /// Apply `declarations` as layer `layer` after checking them. A
    /// later layer replaces the same kind silently, and a removal
    /// drops the kind it names. A reload drops the package's own
    /// earlier-layer kinds that this layer does not restate, so the
    /// layer's declarations are the package's whole contribution;
    /// layers of other owners keep everything. Nothing is applied when
    /// the check fails.
    ///
    /// # Errors
    ///
    /// Returns the first failing declaration.
    pub fn merge_layer(
        &mut self,
        declarations: &ProjectionDeclarations,
        layer: u64,
    ) -> Result<(), ProjectionCheckError> {
        declarations.check()?;
        for decl in &declarations.kinds {
            if !decl.remove {
                continue;
            }
            let restated = declarations
                .kinds
                .iter()
                .any(|other| !other.remove && other.kind == decl.kind);
            if !self.kinds.contains_key(&decl.kind) && !restated {
                return Err(ProjectionCheckError::RemoveMissing {
                    kind: decl.kind.clone(),
                });
            }
        }
        let restated: HashSet<&str> = declarations
            .kinds
            .iter()
            .filter(|decl| !decl.remove)
            .map(|decl| decl.kind.as_str())
            .collect();
        let stale: Vec<String> = self
            .kinds
            .iter()
            .filter(|(_, entry)| {
                entry.provenance.owner == declarations.owner
                    && entry.provenance.layer < layer
                    && !restated.contains(entry.kind.as_str())
            })
            .map(|(kind, _)| kind.clone())
            .collect();
        for kind in stale {
            self.kinds.remove(&kind);
        }
        for decl in &declarations.kinds {
            if decl.remove {
                self.kinds.remove(&decl.kind);
                continue;
            }
            let order = self.order;
            self.order += 1;
            self.kinds.insert(
                decl.kind.clone(),
                ProjectionEntry {
                    id: format!("{}.{}", declarations.owner, decl.kind),
                    kind: decl.kind.clone(),
                    handler: decl.handler.clone().unwrap_or_default(),
                    exact_width: decl.exact_width,
                    order,
                    provenance: Provenance {
                        layer,
                        owner: declarations.owner.clone(),
                        source: "kage.plugin.stav",
                    },
                },
            );
        }
        Ok(())
    }
}

/// One width- and fold-keyed body variant a projection returned.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectionVariant {
    /// Widest terminal the variant does not fit: the client picks the
    /// variant with the largest `min_width` that fits its width.
    pub min_width: u16,
    /// Whether the variant paints a folded block.
    pub folded: bool,
    /// The display body the variant paints.
    pub body: kage_core::display::Body,
}

/// What a projection evaluation left in the retained cache.
#[derive(Clone, Debug, PartialEq)]
pub enum ProjectionFrame {
    /// The handler returned these variants.
    Body(Vec<ProjectionVariant>),
    /// The handler declined the payload, so the client paints the built-in body.
    Removed,
    /// The handler faulted (a raise, a timeout, a wrong version, an
    /// undecodable body): the client paints the built-in body plus a
    /// visible marker naming the package.
    Failed,
}

/// The body record of one variant, read with the display contract's
/// record codec. A wrong version, an unknown kind or rows that do not
/// fit together have no body.
fn decode_body(record: &Value) -> Option<kage_core::display::Body> {
    Details::from_record(&serde_json::json!({
        "version": VERSION,
        "details": { "body": record },
    }))
    .map(|details| details.body)
}

/// Decode one handler output. Every malformed answer is a failure, so
/// a broken projection is visible instead of silently blank.
#[must_use]
fn decode_frame(text: &str) -> ProjectionFrame {
    let failed = || ProjectionFrame::Failed;
    let Ok(Value::Object(output)) = serde_json::from_str::<Value>(text) else {
        return failed();
    };
    if output.get("version") != Some(&Value::from(i64::from(VERSION))) {
        return failed();
    }
    if output.get("remove") == Some(&Value::Bool(true)) {
        return ProjectionFrame::Removed;
    }
    let Some(Value::Array(variants)) = output.get("variants") else {
        return failed();
    };
    if variants.is_empty() {
        return failed();
    }
    let mut decoded = Vec::new();
    for variant in variants {
        let Value::Object(variant) = variant else {
            return failed();
        };
        let Some(min_width) = variant.get("min_width").and_then(Value::as_i64) else {
            return failed();
        };
        let Ok(min_width) = u16::try_from(min_width) else {
            return failed();
        };
        let Some(folded) = variant.get("folded").and_then(Value::as_bool) else {
            return failed();
        };
        let Some(body) = variant.get("body").and_then(decode_body) else {
            return failed();
        };
        decoded.push(ProjectionVariant {
            min_width,
            folded,
            body,
        });
    }
    ProjectionFrame::Body(decoded)
}

/// The variant `pick` chooses: among the variants of the fold state,
/// the largest `min_width` that fits `width`, or the smallest
/// `min_width` when none fits, so a narrow terminal still paints
/// something. `None` when the fold state has no variant at all.
#[must_use]
pub fn pick_variant(
    variants: &[ProjectionVariant],
    width: u16,
    folded: bool,
) -> Option<&ProjectionVariant> {
    let fitting = |folded: bool| {
        variants
            .iter()
            .filter(|variant| variant.folded == folded)
            .collect::<Vec<_>>()
    };
    let own = fitting(folded);
    let candidates = if own.is_empty() {
        fitting(!folded)
    } else {
        own
    };
    candidates
        .iter()
        .filter(|variant| variant.min_width <= width)
        .max_by_key(|variant| variant.min_width)
        .or_else(|| candidates.iter().min_by_key(|variant| variant.min_width))
        .copied()
}

/// One projection evaluation worker: the thread every projection
/// snapshot of a host evaluates on, never the paint thread.
pub(crate) struct Worker {
    tx: Sender<Job>,
    state: Arc<WorkerState>,
}

/// A queued evaluation.
type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct WorkerState {
    in_flight: AtomicUsize,
    missed_render: AtomicBool,
    evaluations: AtomicUsize,
    blocks: Arc<AtomicBool>,
}

/// Shared handle to one projection evaluation worker.
pub(crate) type SharedWorker = Arc<Worker>;

impl Worker {
    /// Start an idle worker.
    ///
    /// # Errors
    ///
    /// Returns the thread creation error.
    pub fn start() -> io::Result<Self> {
        let (tx, rx) = mpsc::channel::<Job>();
        let state = Arc::new(WorkerState::default());
        let flags = Arc::clone(&state);
        thread::Builder::new()
            .name("stav-projection".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if catch_unwind(AssertUnwindSafe(job)).is_err() {
                        finish(&flags);
                    }
                }
            })?;
        Ok(Self { tx, state })
    }

    /// Queue `job` and return a receiver for its result.
    fn queue(
        &self,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<Receiver<()>, mpsc::SendError<Job>> {
        let (tx, rx) = mpsc::channel();
        let state = Arc::clone(&self.state);
        state.in_flight.fetch_add(1, Ordering::SeqCst);
        self.tx
            .send(Box::new(move || {
                job();
                finish(&state);
                drop(tx);
            }))
            .map(|()| rx)
    }

    /// `true` when no evaluation is queued or running.
    fn is_idle(&self) -> bool {
        self.state.in_flight.load(Ordering::SeqCst) == 0
    }

    /// Record that a render skipped an evaluation because the worker
    /// was busy.
    fn note_missed_render(&self) {
        self.state.missed_render.store(true, Ordering::SeqCst);
    }
}

/// Account one finished job. When it was the last in flight and a
/// render was skipped meanwhile, raise the repaid flag so the host
/// repaints and the skipped evaluation happens then.
fn finish(state: &WorkerState) {
    if state.in_flight.fetch_sub(1, Ordering::SeqCst) == 1
        && state.missed_render.swap(false, Ordering::SeqCst)
    {
        state.blocks.store(true, Ordering::SeqCst);
    }
}

/// Retained frames by serialized payload, bounded by dropping the
/// older of two generations when the current one fills up. The full
/// payload string is the key, so distinct payloads can never collide,
/// and a changed host fact (`live`, `phase`, `progress`, `folded`) is
/// a distinct payload that re-evaluates.
#[derive(Default)]
struct FrameCache {
    current: BTreeMap<String, ProjectionFrame>,
    previous: BTreeMap<String, ProjectionFrame>,
    pending: HashSet<String>,
}

/// Frames retained per generation, twice.
const GENERATION: usize = 256;

impl FrameCache {
    fn get(&mut self, key: &str) -> Option<ProjectionFrame> {
        if let Some(frame) = self.current.get(key) {
            return Some(frame.clone());
        }
        let frame = self.previous.remove(key)?;
        self.current.insert(key.to_owned(), frame.clone());
        Some(frame)
    }

    fn insert(&mut self, key: String, frame: ProjectionFrame) {
        if self.current.len() >= GENERATION {
            self.previous = std::mem::take(&mut self.current);
        }
        self.current.insert(key, frame);
    }
}

/// The live context grants the projection snapshots of one host
/// re-check at every evaluation. A projection reads block text, so a
/// package evaluates only while its entry is present; a host revokes
/// by clearing it, which stops the projection at the next evaluation
/// without reaching the package or the retained cache.
#[derive(Clone, Debug, Default)]
pub struct ProjectionGrants {
    granted: Arc<std::sync::Mutex<BTreeSet<String>>>,
}

impl ProjectionGrants {
    /// Grants that name every owner granted here.
    #[must_use]
    pub fn all(owners: &[&str]) -> Self {
        let grants = Self::default();
        for owner in owners {
            grants.set_granted(owner, true);
        }
        grants
    }

    /// Whether `owner` may evaluate right now.
    #[must_use]
    pub fn granted(&self, owner: &str) -> bool {
        lock(&self.granted).contains(owner)
    }

    /// Grant or revoke `owner`. A revoked projection answers nothing
    /// and retains nothing new.
    pub fn set_granted(&self, owner: &str, granted: bool) {
        let mut granted_set = lock(&self.granted);
        if granted {
            granted_set.insert(owner.to_owned());
        } else {
            granted_set.remove(owner);
        }
    }
}

/// One declared projection, ready to evaluate. The host snapshots one
/// of these per merged entry, holding the checked package and the
/// grants in force, so a reload that revokes `context` stops the
/// projection at the next evaluation.
pub struct StavProjection {
    entry: ProjectionEntry,
    package: Arc<Prepared>,
    grants: ProjectionGrants,
    cache: Arc<std::sync::Mutex<FrameCache>>,
    worker: SharedWorker,
}

impl std::fmt::Debug for StavProjection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StavProjection")
            .field("kind", &self.entry.kind)
            .field("owner", &self.entry.provenance.owner)
            .finish_non_exhaustive()
    }
}

impl StavProjection {
    /// Build the projection one merged entry declares, evaluated by
    /// `worker` under `grants`.
    #[must_use]
    pub(crate) fn new(
        entry: ProjectionEntry,
        package: Arc<Prepared>,
        grants: ProjectionGrants,
        worker: SharedWorker,
    ) -> Self {
        Self {
            entry,
            package,
            grants,
            cache: Arc::default(),
            worker,
        }
    }

    /// The block kind this projection paints.
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.entry.kind
    }

    /// The package that declares the projection.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.entry.provenance.owner
    }

    /// Whether every evaluation is keyed to the exact terminal width.
    #[must_use]
    pub fn exact_width(&self) -> bool {
        self.entry.exact_width
    }

    /// Whether the owner still holds the capability a projection needs
    /// to receive block text.
    #[must_use]
    pub fn permitted(&self) -> bool {
        self.grants.granted(&self.entry.provenance.owner)
    }

    /// The retained frame for a host-built `block` payload. `None` while the payload is
    /// not computed yet because the worker is busy or the grant was
    /// revoked; a revoked projection reaches neither package nor cache.
    #[must_use]
    pub fn render(&self, payload: &Value) -> Option<ProjectionFrame> {
        if !self.permitted() {
            return None;
        }
        let key = payload.to_string();
        let mut cache = lock(&self.cache);
        if let Some(frame) = cache.get(&key) {
            return Some(frame);
        }
        if cache.pending.contains(&key) {
            return None;
        }
        if !self.worker.is_idle() {
            self.worker.note_missed_render();
            return None;
        }
        cache.pending.insert(key.clone());
        drop(cache);

        let target = Arc::clone(&self.cache);
        let worker = Arc::clone(&self.worker);
        let state = Arc::clone(&worker.state);
        let package = Arc::clone(&self.package);
        let handler = self.entry.handler.clone();
        let job_key = key.clone();
        let queued = worker.queue(move || {
            let frame = evaluate(&package, &handler, &job_key);
            let mut cache = lock(&target);
            cache.pending.remove(&job_key);
            cache.insert(job_key.clone(), frame.clone());
            state.evaluations.fetch_add(1, Ordering::SeqCst);
            state.blocks.store(true, Ordering::SeqCst);
        });
        let Ok(done) = queued else {
            lock(&self.cache).pending.remove(&key);
            return None;
        };
        let _ = done.recv_timeout(COLD_WAIT);
        lock(&self.cache).get(&key)
    }

    /// How many package evaluations this snapshot has served. The
    /// paint path never raises it: paint reads retained output and
    /// re-checks it, so a test can pin the count while
    /// it paints.
    #[must_use]
    pub fn evaluation_count(&self) -> u64 {
        u64::try_from(self.worker.state.evaluations.load(Ordering::SeqCst)).unwrap_or(u64::MAX)
    }

    /// Whether a missed render was repaid since the last read. The
    /// live host wiring reads this to schedule a repaint; until that
    /// wiring ships, convergence happens on the next paint's re-render.
    #[must_use]
    #[allow(dead_code)]
    pub fn blocks_repaid(&self) -> bool {
        self.worker.state.blocks.swap(false, Ordering::SeqCst)
    }
}

/// Evaluate one payload on the worker: the checked package serves the
/// handler under the shared evaluation budget, and the typed output is
/// decoded once. Every fault is a retained failure, never a panic.
fn evaluate(package: &Prepared, handler: &str, payload: &str) -> ProjectionFrame {
    if payload.len() > PAYLOAD_BYTES {
        return ProjectionFrame::Failed;
    }
    let deadline = Instant::now() + EVALUATION_BUDGET;
    match package.call(handler, stav::Value::Str(payload.to_owned()), deadline) {
        Ok(stav::Value::Str(text)) if text.len() <= FRAME_BYTES => decode_frame(&text),
        _ => ProjectionFrame::Failed,
    }
}

/// The snapshot of live projections one host registers into its block
/// registry: one renderer per merged entry whose package is among
/// `packages`, all served by one fresh worker.
///
/// # Errors
///
/// Returns the worker start error after the snapshot is abandoned.
pub fn snapshot_renderers(
    registry: &ProjectionRegistry,
    packages: &[Arc<Prepared>],
    grants: &ProjectionGrants,
) -> io::Result<Vec<Arc<StavProjection>>> {
    let worker = Arc::new(Worker::start()?);
    Ok(registry
        .in_load_order()
        .into_iter()
        .filter_map(|entry| {
            let package = packages
                .iter()
                .find(|package| package.registration().owner == entry.provenance.owner)?
                .clone();
            Some(Arc::new(StavProjection::new(
                entry.clone(),
                package,
                grants.clone(),
                Arc::clone(&worker),
            )))
        })
        .collect())
}

#[cfg(test)]
mod tests;
