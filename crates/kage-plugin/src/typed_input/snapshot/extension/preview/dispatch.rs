//! Bounded dispatch for an inactive native host. The host serializes admission,
//! revocation and delivery outside engine locks. Workers only evaluate Stav.
//! No channel carries a native command, permission response or host service.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use kage_core::SessionId;

use super::{
    CancelToken, Capability, EXTENSIONS, INPUT_BYTES, InputError, Prepared, Proposal, active,
    invalid,
};

const LANES: usize = 2;
const PER_LANE: usize = 4;
const SLOTS: usize = LANES * PER_LANE;
const BUDGET: Duration = Duration::from_millis(100);

/// The budget one dispatch batch shares, exposed so the hook catalog
/// builds its deadlines from the same number.
pub(crate) fn worker_budget() -> Duration {
    BUDGET
}

type Generation = [Prepared];

/// Unique attachment to one immutable set of checked grants. Capture this
/// when publishing an event. Looking up the session later can target a
/// different attachment. Clones do not pin a program.
#[derive(Clone)]
pub struct Binding(Arc<SessionId>);

impl Binding {
    /// Session that supplied this binding, even after revocation.
    #[must_use]
    pub fn session(&self) -> SessionId {
        *self.0
    }
}

struct Owner {
    binding: Binding,
    generation: Arc<Generation>,
}

/// One invocation. Keeping an old handle retains neither programs nor text.
#[derive(Clone)]
pub struct Request(Arc<Call>);

impl Request {
    /// Whether two handles refer to exactly the same admission.
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

struct Call {
    binding: Binding,
    deadline: Instant,
    cancel: CancelToken,
    lane: usize,
    command_package: Option<usize>,
}

struct Pending {
    request: Request,
    ready: Option<Vec<Proposal>>,
}

/// The result of a validation pass. Successful work remains charged until
/// the host delivers, cancels or revokes it. Failures release their slot.
pub struct Completion {
    /// Identity of the invocation that finished.
    pub request: Request,
    /// Whether the whole batch is eligible for a final authority check.
    pub result: Result<(), InputError>,
}

enum Event {
    Finish(i64),
    Command {
        package: usize,
        name: String,
        input: String,
    },
}

struct Work {
    request: Request,
    generation: Arc<Generation>,
    event: Event,
}

struct Reply {
    request: Request,
    result: Result<Vec<Proposal>, InputError>,
}

impl Work {
    fn run(&self) -> Result<Vec<Proposal>, InputError> {
        let call = &self.request.0;
        match &self.event {
            Event::Finish(count) => Prepared::preview_finish(
                &self.generation.iter().collect::<Vec<_>>(),
                *count,
                call.deadline,
                &call.cancel,
            ),
            Event::Command {
                package,
                name,
                input,
            } => self.generation[*package]
                .preview_command(name, input, call.deadline, &call.cancel)
                .map(|one| one.into_iter().collect()),
        }
    }
}

fn worker(input: &Receiver<Work>, output: &Sender<Reply>) {
    while let Ok(work) = input.recv() {
        let result = catch_unwind(AssertUnwindSafe(|| work.run()))
            .unwrap_or_else(|_| Err(invalid("dispatch-worker")));
        let request = work.request;
        drop(work.generation);
        drop(work.event);
        if output.send(Reply { request, result }).is_err() {
            break;
        }
    }
}

/// Two fixed workers share eight outstanding slots. Each lane owns at most
/// four across its queue, active call, replies and held deliveries combined.
/// Each session has at most one, including cancelled work awaiting drain.
/// A finish event runs up to four sequential calls with one 100 ms deadline
/// and at most 2,560 bytes of badge text. An explicit command runs once with
/// up to 512 input bytes and 640 insertion bytes. Each call uses the preview
/// limits. Queue storage includes one copy of the registered local name
/// and input. The interpreter receives one additional input copy. Dropping
/// this host cancels all requests and joins both workers.
pub struct Dispatcher {
    current: Arc<Generation>,
    retired: Option<Weak<Generation>>,
    owners: BTreeMap<SessionId, Owner>,
    pending: BTreeMap<SessionId, Pending>,
    lanes: Vec<(Sender<Work>, JoinHandle<()>)>,
    replies: Receiver<Reply>,
}

impl Dispatcher {
    /// Start an empty host. No engine or transport is attached.
    ///
    /// # Errors
    ///
    /// Returns the thread creation error after joining any started worker.
    pub fn start() -> std::io::Result<Self> {
        let (output, replies) = bounded(SLOTS);
        let mut host = Self {
            current: Arc::default(),
            retired: None,
            owners: BTreeMap::new(),
            pending: BTreeMap::new(),
            lanes: Vec::new(),
            replies,
        };
        for _ in 0..LANES {
            let (jobs, input) = bounded(PER_LANE);
            let sender = output.clone();
            let handle = thread::Builder::new()
                .name("stav-handler".into())
                .spawn(move || worker(&input, &sender))?;
            host.lanes.push((jobs, handle));
        }
        Ok(host)
    }

    /// Select checked programs for future bindings. Existing bindings keep
    /// their original programs and grants. The host must explicitly revoke
    /// any attachment whose authority has ended, even on a failed reload.
    ///
    /// # Errors
    ///
    /// Refuses duplicate owners, more than four packages, or another reload
    /// while an older generation is still retained by an owner or worker.
    pub fn install(&mut self, packages: Vec<Prepared>) -> Result<(), InputError> {
        if self.retired.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(invalid("dispatch-retiring"));
        }
        Prepared::check_packages(&packages.iter().take(EXTENSIONS + 1).collect::<Vec<_>>())?;
        self.retired = (!self.current.is_empty()).then(|| Arc::downgrade(&self.current));
        self.current = packages.into();
        Ok(())
    }

    /// Install a package list the caller already shares, so a caller
    /// that keeps its own reference (the dormant timer scheduler) does
    /// not need a clone. Same checks and refusals as [`Self::install`].
    ///
    /// # Errors
    ///
    /// Same refusals as [`Self::install`].
    pub fn install_shared(&mut self, packages: Arc<[Prepared]>) -> Result<(), InputError> {
        if self.retired.as_ref().and_then(Weak::upgrade).is_some() {
            return Err(invalid("dispatch-retiring"));
        }
        Prepared::check_packages(&packages.iter().take(EXTENSIONS + 1).collect::<Vec<_>>())?;
        self.retired = (!self.current.is_empty()).then(|| Arc::downgrade(&self.current));
        self.current = packages;
        Ok(())
    }

    /// Attach a session to the current approved generation. Rebinding the
    /// same session revokes the previous attachment, even on the same program.
    ///
    /// # Errors
    ///
    /// Refuses a ninth concurrent attachment.
    pub fn bind(&mut self, session: SessionId) -> Result<Binding, InputError> {
        if let Some(old) = self.owners.get(&session) {
            self.revoke(&old.binding.clone());
        } else if self.owners.len() == SLOTS {
            return Err(invalid("dispatch-owner-limit"));
        }
        let binding = Binding(Arc::new(session));
        self.owners.insert(
            session,
            Owner {
                binding: binding.clone(),
                generation: Arc::clone(&self.current),
            },
        );
        Ok(binding)
    }

    fn owner(&self, binding: &Binding) -> Result<&Owner, InputError> {
        self.owners
            .get(&binding.session())
            .filter(|owner| Arc::ptr_eq(&owner.binding.0, &binding.0))
            .ok_or_else(|| invalid("dispatch-revoked"))
    }

    /// End this attachment and all of its grants. A stale handle cannot
    /// revoke a newer attachment. Drain any outstanding worker reply.
    pub fn revoke(&mut self, binding: &Binding) {
        if self.owner(binding).is_ok() {
            self.owners.remove(&binding.session());
            if let Some(work) = self.pending.get(&binding.session()) {
                self.cancel(&work.request.clone());
            }
        }
    }

    /// Stop one request. Queued and running calls keep their slot until
    /// drained by `wait`. Already validated text is discarded immediately.
    pub fn cancel(&mut self, request: &Request) {
        let id = request.0.binding.session();
        if let Some(pending) = self.pending.get(&id)
            && pending.request.same(request)
        {
            request.0.cancel.cancel();
            if pending.ready.is_some() {
                self.pending.remove(&id);
            }
        }
    }

    /// Offer one automatic finish event with its original publication time.
    /// Only scoped badges can result. Never waits for a worker.
    ///
    /// # Errors
    ///
    /// Refuses stale or expired events and saturated owners or workers.
    pub fn finish(
        &mut self,
        binding: &Binding,
        count: i64,
        published: Instant,
    ) -> Result<Request, InputError> {
        self.offer(binding, published, Event::Finish(count))
    }

    /// Offer an explicit user invocation of a qualified `package.command`.
    /// The trusted host supplies the binding and intent at the user gesture.
    /// Never call this from an automatic event or interpret the resulting
    /// draft text as a command.
    ///
    /// # Errors
    ///
    /// Refuses unknown or ungranted commands, oversized input, stale owners
    /// and busy workers or sessions.
    pub fn user_command(
        &mut self,
        binding: &Binding,
        id: &str,
        input: &str,
    ) -> Result<Request, InputError> {
        let published = Instant::now();
        if input.len() > INPUT_BYTES {
            return Err(invalid("preview-input-limit"));
        }
        let unknown = || invalid("dispatch-command");
        if id.len() > crate::typed_input::syntax::FILE_BYTES {
            return Err(unknown());
        }
        let (owner, name) = id.split_once('.').ok_or_else(unknown)?;
        let package = self
            .owner(binding)?
            .generation
            .iter()
            .position(|p| {
                let reg = &p.registration;
                reg.owner == owner
                    && reg.commands.contains_key(name)
                    && reg.capabilities.contains(&Capability::DraftInsert)
            })
            .ok_or_else(unknown)?;
        self.offer(
            binding,
            published,
            Event::Command {
                package,
                name: name.to_owned(),
                input: input.to_owned(),
            },
        )
    }

    fn offer(
        &mut self,
        binding: &Binding,
        published: Instant,
        event: Event,
    ) -> Result<Request, InputError> {
        let owner = self.owner(binding)?;
        let now = Instant::now();
        if published > now || now.duration_since(published) >= BUDGET {
            return Err(invalid("dispatch-expired"));
        }
        let session = binding.session();
        if self.pending.contains_key(&session) {
            return Err(invalid("dispatch-busy"));
        }
        let mut loads = [0; LANES];
        for pending in self.pending.values() {
            loads[pending.request.0.lane] += 1;
        }
        let lane = usize::from(loads[0] > loads[1]);
        if loads[lane] == PER_LANE {
            return Err(invalid("dispatch-full"));
        }
        let request = Request(Arc::new(Call {
            binding: binding.clone(),
            deadline: published + BUDGET,
            cancel: CancelToken::new(),
            lane,
            command_package: match event {
                Event::Command { package, .. } => Some(package),
                Event::Finish(_) => None,
            },
        }));
        let work = Work {
            request: request.clone(),
            generation: Arc::clone(&owner.generation),
            event,
        };
        self.lanes[lane]
            .0
            .try_send(work)
            .map_err(|_| invalid("dispatch-worker"))?;
        self.pending.insert(
            session,
            Pending {
                request: request.clone(),
                ready: None,
            },
        );
        Ok(request)
    }

    /// Receive one worker result, validating the entire batch before any
    /// delivery. Call only outside engine locks. A timeout leaves the work
    /// charged and cancellable. Continue draining after cancellation.
    ///
    /// # Errors
    ///
    /// Returns a channel error on timeout or shutdown. The completion
    /// itself reports evaluation, deadline and authorization failures.
    pub fn wait(&mut self, timeout: Duration) -> Result<Completion, RecvTimeoutError> {
        let Reply { request, result } = self.replies.recv_timeout(timeout)?;
        let id = request.0.binding.session();
        if !self
            .pending
            .get(&id)
            .is_some_and(|p| p.request.same(&request))
        {
            return Ok(Completion {
                request,
                result: Err(invalid("dispatch-stale")),
            });
        }
        let result = result.and_then(|batch| {
            self.check(&request, &batch)?;
            self.pending
                .get_mut(&id)
                .ok_or_else(|| invalid("dispatch-stale"))?
                .ready = Some(batch);
            Ok(())
        });
        if result.is_err() {
            self.pending.remove(&id);
        }
        Ok(Completion { request, result })
    }

    fn check(&self, request: &Request, batch: &[Proposal]) -> Result<(), InputError> {
        let call = &request.0;
        let owner = self.owner(&call.binding)?;
        active(call.deadline, &call.cancel)?;
        let generation = &owner.generation;
        for proposal in batch {
            // A gated session effect needs the session_write grant on
            // the proposing package, whatever else it holds.
            if proposal
                .session
                .iter()
                .any(crate::stav_sessions::requires_session_write)
                && !generation.iter().any(|package| {
                    let reg = &package.registration;
                    reg.owner == proposal.owner
                        && reg.revision == proposal.revision
                        && reg.capabilities.contains(&Capability::SessionWrite)
                })
            {
                return Err(invalid("session-write-required"));
            }
            let valid = generation.iter().enumerate().any(|(index, package)| {
                let reg = &package.registration;
                reg.owner == proposal.owner
                    && reg.revision == proposal.revision
                    && reg.capabilities.contains(&proposal.kind)
                    && match call.command_package {
                        Some(target) => index == target && proposal.kind == Capability::DraftInsert,
                        None => {
                            reg.on_finish.is_some() && proposal.kind == Capability::SessionStatus
                        }
                    }
            });
            if !valid {
                return Err(invalid("dispatch-unauthorized"));
            }
        }
        Ok(())
    }

    /// Recheck the original attachment, request, grants and deadline at
    /// consumption. Invoke the host once with the complete scoped batch.
    /// The sink must consume synchronously without forwarding authority.
    ///
    /// # Errors
    ///
    /// Refuses stale, stopped, unvalidated or previously consumed work.
    pub fn deliver(
        &mut self,
        request: &Request,
        consume: impl FnOnce(SessionId, &[Proposal]),
    ) -> Result<(), InputError> {
        let id = request.0.binding.session();
        let pending = self
            .pending
            .get_mut(&id)
            .filter(|p| p.request.same(request))
            .ok_or_else(|| invalid("dispatch-stale"))?;
        let batch = pending
            .ready
            .take()
            .ok_or_else(|| invalid("dispatch-pending"))?;
        self.pending.remove(&id);
        self.check(request, &batch)?;
        consume(id, &batch);
        Ok(())
    }
}

impl Drop for Dispatcher {
    fn drop(&mut self) {
        for pending in self.pending.values() {
            pending.request.0.cancel.cancel();
        }
        for (sender, handle) in self.lanes.drain(..) {
            drop(sender);
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests;
