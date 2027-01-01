//! What a package keeps when the packages are loaded again.
//!
//! An edit to one package must not disturb the others. A package whose
//! version stays is the same [`Prepared`] in the new host, its heir, and
//! goes on there: with its pending timers, what it shows and changed, and
//! the handlers that already ran once. The old host may still be at work,
//! for a run that started with it or a program that has not ended. What
//! such a package does there counts in the newest host that has it. Once
//! a later edit replaced or removed the package, the old host is on its
//! own again.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use kage_core::options::{OptionChange, OptionSource, lookup};
use kage_core::sync::lock;

use super::{Answer, Caller, EMIT_DEPTH, Event, Shared, log};
use crate::effects::Effect;
use crate::error::PluginError;
use crate::options;
use crate::typed_input::extension::Prepared;

/// What every host with the same version of a package shares.
#[derive(Default)]
pub(super) struct Common {
    /// How many hosts have it at work.
    pub(super) hosts: AtomicUsize,
    /// Ends its programs, once no host has it at work.
    pub(super) stop: Arc<AtomicBool>,
    /// The handlers that run once and did, by id.
    spent: Mutex<BTreeSet<String>>,
}

impl Common {
    /// Whether the handler `id` that runs once may run now.
    pub(super) fn spend(&self, id: &str) -> bool {
        lock(&self.spent).insert(id.to_owned())
    }
}

/// What the packages of a host changed for as long as they are loaded.
#[derive(Default)]
pub(super) struct Lasting {
    /// The changes in effect, oldest first, by package.
    effects: Vec<(usize, Effect)>,
    heir: Option<Heir>,
}

/// The host that took over, and the place there of each package that
/// stays.
struct Heir {
    host: Arc<Shared>,
    packages: BTreeMap<usize, usize>,
}

impl Lasting {
    /// Remember `effect`, in place of the one it overrides.
    fn remember(&mut self, package: usize, effect: Effect) {
        self.effects
            .retain(|(owner, before)| *owner != package || !overrides(&effect, before));
        self.effects.push((package, effect));
    }
}

/// Whether `effect` leaves nothing of `before`.
fn overrides(effect: &Effect, before: &Effect) -> bool {
    match (effect, before) {
        (Effect::Badge(_), Effect::Badge(_)) => true,
        (Effect::SetOption { name: a, .. }, Effect::SetOption { name: b, .. })
        | (Effect::Highlight { group: a, .. }, Effect::Highlight { group: b, .. }) => a == b,
        (Effect::Slot { slot: a, .. }, Effect::Slot { slot: b, .. }) => a == b,
        _ => false,
    }
}

impl Shared {
    /// What `package` shares, when this host has the same version of it.
    pub(super) fn common_of(&self, package: &Arc<Prepared>) -> Option<Arc<Common>> {
        let same = |p| Arc::ptr_eq(p, package);
        let place = self.packages.iter().position(same)?;
        Some(Arc::clone(&self.common[place]))
    }

    /// Let the packages of this host that `host` runs too go on there.
    pub(super) fn hand_over(&self, host: &Arc<Self>) {
        let place = |package| host.packages.iter().position(|p| Arc::ptr_eq(p, package));
        let packages: BTreeMap<usize, usize> = self
            .packages
            .iter()
            .enumerate()
            .filter_map(|(old, package)| Some((old, place(package)?)))
            .collect();
        let mut lasting = lock(&self.lasting);
        for (package, effect) in std::mem::take(&mut lasting.effects) {
            let Some(package) = packages.get(&package) else {
                continue;
            };
            if self.was_overridden(&effect) {
                continue;
            }
            match host.change(*package, &effect) {
                Ok(_) => lock(&host.lasting).remember(*package, effect),
                Err(error) => {
                    let owner = &host.packages[*package].registration().owner;
                    log(&host.sink, owner, &error);
                }
            }
        }
        let timers = std::mem::take(&mut lock(&self.state).timers);
        let (moved, left) = timers
            .into_iter()
            .partition(|((package, _), _)| packages.contains_key(package));
        lock(&self.state).timers = left;
        let mut state = lock(&host.state);
        let moved: BTreeMap<_, _> = moved;
        for ((package, key), mut timer) in moved {
            state.armed += 1;
            timer.id = state.armed;
            state.timers.insert((packages[&package], key), timer);
        }
        drop(state);
        host.wake.notify_all();
        lasting.heir = Some(Heir {
            host: Arc::clone(host),
            packages,
        });
    }

    /// Whether `effect` set an option that the user changed since.
    fn was_overridden(&self, effect: &Effect) -> bool {
        let Effect::SetOption { name, .. } = effect else {
            return false;
        };
        lock(&self.options.store).source(name) != Some(OptionSource::Package)
    }

    /// The newest host that has `package` at work, when it is not this one.
    fn heir(&self, package: usize) -> Option<(Arc<Self>, usize)> {
        newest(&lock(&self.lasting), package)
    }

    /// Carry out an effect that outlasts its handler, where the package of
    /// `caller` is at work now.
    pub(super) fn last(&self, caller: Caller, effect: Effect) -> Result<(), String> {
        let mut lasting = lock(&self.lasting);
        if let Some((host, package)) = newest(&lasting, caller.package) {
            drop(lasting);
            return host.last(Caller { package, ..caller }, effect);
        }
        match effect {
            Effect::Arm(arm) => return self.arm(caller, arm),
            Effect::Cancel(key) => {
                lock(&self.state).timers.remove(&(caller.package, key));
                return Ok(());
            }
            Effect::Note(text) => {
                lock(&self.sink).notify(&text);
                return Ok(());
            }
            Effect::RestartMcp(server) => {
                lock(&self.mcp_restarts).push((caller.session, server));
                return Ok(());
            }
            Effect::SetOption { .. } if caller.depth >= EMIT_DEPTH => {
                return Err(format!("set_option: more than {EMIT_DEPTH} events deep"));
            }
            _ => {}
        }
        let change = self.change(caller.package, &effect)?;
        lasting.remember(caller.package, effect);
        drop(lasting);
        if let Some(change) = change {
            self.enqueue(Event {
                name: "option_set".to_owned(),
                matched: Some(change.name.to_owned()),
                payload: options::event(&change),
                session: caller.session,
                prompt: caller.prompt,
                emitter: None,
                depth: caller.depth + 1,
            });
        }
        Ok(())
    }

    /// Apply a change that stays until the package is gone, and return the
    /// option it changed.
    fn change(&self, package: usize, effect: &Effect) -> Result<Option<OptionChange>, String> {
        let owner = &self.packages[package].registration().owner;
        match effect {
            Effect::Badge(text) if text.is_empty() => {
                lock(&self.status).remove(owner);
            }
            Effect::Badge(text) => {
                lock(&self.status).insert(owner.clone(), text.clone());
            }
            Effect::Highlight { group, spec } => lock(&self.options.highlights)
                .set(group, spec.clone())
                .map_err(|error| format!("highlight: {error}"))?,
            Effect::Slot { slot, spec } => self.slots.set_package(*slot, spec.clone()),
            Effect::SetOption { name, value } => {
                return lookup(name)
                    .and_then(|option| option.parse(value))
                    .map_err(PluginError::from)
                    .and_then(|value| self.options.set(name, value, OptionSource::Package))
                    .map_err(|error| format!("set_option: {error}"));
            }
            _ => {}
        }
        Ok(None)
    }

    /// Queue the answer of a request this host started.
    pub(super) fn answered(&self, answer: Answer) {
        let heir = self.heir(answer.caller.package);
        let mut state = lock(&self.state);
        state.running -= 1;
        match heir {
            None => state.answers.push_back(answer),
            Some((host, package)) => {
                drop(state);
                let caller = Caller {
                    package,
                    ..answer.caller
                };
                let answer = Answer { caller, ..answer };
                lock(&host.state).answers.push_back(answer);
                host.wake.notify_all();
            }
        }
        self.wake.notify_all();
    }

    /// Count this host among the ones that have its packages at work.
    pub(super) fn start_work(&self) {
        for common in &self.common {
            common.hosts.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// End the programs of the packages that no other host has at work.
    pub(super) fn end_work(&self) {
        for common in &self.common {
            if common.hosts.fetch_sub(1, Ordering::SeqCst) == 1 {
                common.stop.store(true, Ordering::SeqCst);
            }
        }
    }
}

/// The newest host at work with `package`, of the ones after the host
/// that `lasting` belongs to.
fn newest(lasting: &Lasting, package: usize) -> Option<(Arc<Shared>, usize)> {
    let heir = lasting.heir.as_ref()?;
    let package = *heir.packages.get(&package)?;
    let host = Arc::clone(&heir.host);
    let after = lock(&host.lasting);
    if after.heir.is_some() {
        return newest(&after, package);
    }
    let ended = lock(&host.state).ends.is_some();
    drop(after);
    (!ended).then_some((host, package))
}
