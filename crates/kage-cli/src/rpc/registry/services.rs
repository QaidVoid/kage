//! Native endpoint for one negotiated peer. Only the host can select
//! targets. Each issued view is good for one action on one attachment.
//! No transport routes legacy requests through this endpoint.

use std::path::Path;

use kage_acp::acp::OptionSetRequest;
use kage_acp::acp::services::{
    Credential, Edit, Handler, Negotiated, Origin, Purpose, SavedOption, Scope, Service,
};
use kage_core::SessionId;
use kage_core::config::composition::Origin as Layer;
use kage_core::options::OptionDef;
use kage_plugin::typed_input::extension::Registration;
use kage_plugin::typed_input::settings::managed::writer::Inspection;

use crate::auth::{AuthStore, Credential as Stored};

mod destination;
use destination::Destination;

const STALE: &str = "This view changed. Refresh it before trying again.";
const DENIED: &str = "This action is unavailable for the selected target.";
const STORAGE: &str = "The credential could not be stored. Check private storage and retry.";

enum Review<'a> {
    Option(&'a Inspection<'a>, &'static OptionDef),
    Handler(&'a Registration, &'a str),
    Probe(Purpose, &'a str),
    Save {
        provider: &'a str,
        destination: Destination<'a>,
        prior: Option<Stored>,
        direct: bool,
    },
}

struct Peer<'a> {
    services: Negotiated,
    high: u64,
    session: Option<SessionId>,
    issued: Option<(Scope, Review<'a>)>,
}

impl<'a> Peer<'a> {
    fn new(services: Negotiated) -> Self {
        Self {
            services,
            high: 0,
            session: None,
            issued: None,
        }
    }

    fn attach(&mut self, session: SessionId, id: u64) -> Result<(), &'static str> {
        if id <= self.high {
            return Err(STALE);
        }
        self.high = id;
        self.session = Some(session);
        self.issued = None;
        Ok(())
    }

    fn detach(&mut self) {
        self.session = None;
        self.issued = None;
    }

    fn issue(&mut self, review: Review<'a>) -> Result<Scope, &'static str> {
        self.issued = None;
        let session = self.session.ok_or(STALE)?;
        let service = match &review {
            Review::Option(_, _) => Service::Writer,
            Review::Handler(registration, command) => {
                if !registration.commands.contains_key(*command) {
                    return Err(DENIED);
                }
                Service::Handler
            }
            Review::Probe(Purpose::Save, _) => return Err(DENIED),
            Review::Probe(_, _) => Service::Probe,
            Review::Save { .. } => Service::Save,
        };
        self.services.require(service)?;
        let scope = Scope {
            session_id: session.to_string(),
            attach_id: self.high,
            expected_revision: ulid::Ulid::generate().to_string(),
        };
        self.issued = Some((scope.clone(), review));
        Ok(scope)
    }

    fn review_save(&mut self, provider: &'a str, path: &'a Path) -> Result<Scope, &'static str> {
        self.issued = None;
        self.services.require(Service::Save)?;
        if self.session.is_none() || provider.trim().is_empty() {
            return Err(DENIED);
        }
        let destination = Destination::capture(path)?;
        let store = destination.read()?;
        let prior = store.credential(provider).cloned();
        self.issue(Review::Save {
            provider,
            destination,
            prior,
            direct: store.providers.contains_key(provider),
        })
    }

    fn take(&mut self, scope: &Scope) -> Result<Review<'a>, &'static str> {
        if !self
            .issued
            .as_ref()
            .is_some_and(|(current, _)| current == scope)
        {
            return Err(STALE);
        }
        self.issued.take().map(|(_, review)| review).ok_or(STALE)
    }

    fn edit(&mut self, edit: Edit) -> Result<SavedOption, &'static str> {
        self.services.require(Service::Writer)?;
        let Review::Option(inspection, def) = self.take(&edit.scope)? else {
            return Err(DENIED);
        };
        if !def.toml.split('.').eq(edit.path.iter().map(String::as_str)) {
            return Err(DENIED);
        }
        let req = OptionSetRequest {
            name: def.name.into(),
            value: edit.value,
        };
        let origin = super::set_managed(inspection, &req).map_err(
            |_| "Settings were not saved. Refresh and check the value and private storage.",
        )?;
        let origin = match origin {
            Layer::Default => Origin::Default,
            Layer::User => Origin::User,
            Layer::Managed => Origin::Managed,
            Layer::Project => Origin::Project,
            Layer::Environment => Origin::Environment,
        };
        Ok(SavedOption {
            option_path: edit.path,
            origin,
        })
    }

    /// Validate identity only. Dispatch still needs live generation and
    /// owner checks, current consent and a user gesture.
    fn handler(&mut self, id: &Handler, live: &Registration) -> Result<(), &'static str> {
        self.services.require(Service::Handler)?;
        let Review::Handler(registration, command) = self.take(&id.scope)? else {
            return Err(DENIED);
        };
        if registration.revision != live.revision
            || registration.owner != live.owner
            || id.owner != live.owner
            || id.command != command
            || !live.commands.contains_key(command)
        {
            return Err(STALE);
        }
        Ok(())
    }

    /// Route the supplied credential only to the authorized native probe.
    /// No remote diagnostic or provider response is returned by this gate.
    fn probe(
        &mut self,
        req: &Credential,
        run: impl FnOnce(Purpose, &str, &str) -> bool,
    ) -> Result<(), &'static str> {
        self.services.require(Service::Probe)?;
        let Review::Probe(purpose, target) = self.take(&req.scope)? else {
            return Err(DENIED);
        };
        if req.purpose != purpose
            || req.target != target
            || target.trim().is_empty()
            || req.key.trim().is_empty()
        {
            return Err(DENIED);
        }
        if run(purpose, target, req.key.trim()) {
            Ok(())
        } else {
            Err("The requested credential check failed.")
        }
    }

    fn save(&mut self, req: &Credential) -> Result<(), &'static str> {
        self.services.require(Service::Save)?;
        let Review::Save {
            provider,
            destination,
            prior,
            direct,
        } = self.take(&req.scope)?
        else {
            return Err(DENIED);
        };
        if req.purpose != Purpose::Save || req.target != provider || req.key.trim().is_empty() {
            return Err(DENIED);
        }
        let _lock = destination.lock()?;
        let mut store = destination.read()?;
        if store.providers.contains_key(provider) != direct
            || store.credential(provider) != prior.as_ref()
        {
            return Err(STALE);
        }
        store.set_api_key(provider, req.key.trim());
        destination.publish(&store)
    }
}

#[cfg(test)]
mod tests;
