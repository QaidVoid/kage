//! Optional native host services. Both initialization messages must opt in.
//! These records are separate from legacy script, callback and option calls.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    InitializeRequest, InitializeResponse, KageAgentInfo, KageClientCapabilities, PROTOCOL_VERSION,
};

/// One side's advertised version and independent capabilities.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    /// Version of the service request and reply vocabulary.
    pub schema: u32,
    /// Supports revision-checked managed option updates.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub writer: bool,
    /// Supports explicit test, directory and credential storage requests.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub credentials: bool,
    /// Version of the checked package descriptor. Zero means unavailable.
    #[serde(default)]
    pub descriptor: u32,
    /// Supports attachment-scoped extension handlers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handlers: bool,
}

/// Treat malformed optional metadata as unsupported, without failing ACP.
pub(crate) fn read_offer<'de, D, T>(de: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = serde_json::Value::deserialize(de)?;
    if !raw.is_object() {
        return Ok(None);
    }
    Ok(serde_json::from_value(raw).ok())
}

/// The kage facts both endpoints sent, when they agreed on a base ACP
/// version this crate implements. Optional features need both.
pub(crate) fn kage_peers<'a>(
    request: &'a InitializeRequest,
    response: &'a InitializeResponse,
) -> Option<(&'a KageClientCapabilities, &'a KageAgentInfo)> {
    if response.protocol_version != PROTOCOL_VERSION
        || request.protocol_version < response.protocol_version
    {
        return None;
    }
    let client = request.client_capabilities.meta.as_ref()?.kage.as_ref()?;
    let agent = response.meta.as_ref()?.kage.as_ref()?;
    Some((client, agent))
}

/// Features agreed by the two endpoints. This cannot grant access to any
/// session, setting, credential or package by itself.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Negotiated {
    common: Offer,
    client_host: bool,
}

/// Intersect offers after the local host version check and base ACP handshake.
/// Unknown schemas, missing offers and an incompatible ACP version leave
/// the optional services disabled. Legacy plugin hosting alone grants none.
#[must_use]
pub fn negotiate(request: &InitializeRequest, response: &InitializeResponse) -> Negotiated {
    let pair = kage_peers(request, response)
        .and_then(|(client, agent)| client.services.zip(agent.services));
    let Some((a, b)) = pair else {
        return Negotiated::default();
    };
    if a.schema != 1 || b.schema != 1 {
        return Negotiated::default();
    }
    let descriptor = a.descriptor == 1 && b.descriptor == 1;
    let handlers = descriptor && a.handlers && b.handlers;
    Negotiated {
        common: Offer {
            schema: 1,
            writer: a.writer && b.writer,
            credentials: a.credentials && b.credentials,
            descriptor: u32::from(descriptor),
            handlers,
        },
        client_host: handlers && request.client_capabilities.hosts_plugins(),
    }
}

/// Service a peer is about to request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Service {
    /// Explicit managed setting changes.
    Writer,
    /// Credential test or directory access without persistence.
    Probe,
    /// A separately confirmed credential save.
    Save,
    /// Read checked version-one descriptors.
    Descriptor,
    /// Install a checked package through the native transaction.
    Install,
    /// Invoke a scoped host handler.
    Handler,
    /// Serve reverse handler requests on this connection.
    ClientHost,
}

impl Negotiated {
    /// Check protocol support before dispatch or mutation.
    ///
    /// # Errors
    ///
    /// Returns a fixed upgrade message when a required capability is absent.
    pub fn require(self, service: Service) -> Result<(), &'static str> {
        let enabled = match service {
            Service::Writer => self.common.writer,
            Service::Probe => self.common.credentials,
            Service::Save => self.common.writer && self.common.credentials,
            Service::Descriptor => self.common.descriptor == 1,
            Service::Install => self.common.descriptor == 1 && self.common.writer,
            Service::Handler => self.common.handlers,
            Service::ClientHost => self.client_host,
        };
        if enabled {
            Ok(())
        } else {
            Err("Upgrade both peers and reconnect with the required Kage service enabled.")
        }
    }
}

/// The exact settings or extension view issued by the host on one connection.
/// A revision is an opaque host identifier, never source text or a secret.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Scope {
    /// Session to which the client attached.
    pub session_id: String,
    /// Monotonically increasing connection-local attachment.
    pub attach_id: u64,
    /// Revision of the reviewed settings or registrations.
    pub expected_revision: String,
}

/// The winning native configuration layer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Bundled defaults.
    Default,
    /// User-authored settings.
    User,
    /// Host-managed user overrides.
    Managed,
    /// Approved project data.
    Project,
    /// Environment overrides.
    Environment,
}

/// A managed edit on a registered path. Use a dedicated method with no
/// legacy option-name fallback.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Edit {
    /// Exact inspection from which the control was populated.
    pub scope: Scope,
    /// Literal path segments, independent of display names or file format.
    #[serde(rename = "optionPath")]
    pub path: Vec<String>,
    /// An option scalar validated by the native registry.
    pub value: serde_json::Value,
}

/// Acknowledges a saved option without returning private configuration data.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavedOption {
    /// Registered path as literal segments.
    pub option_path: Vec<String>,
    /// Layer providing the effective value after the write.
    pub origin: Origin,
}

/// A command registration in one attachment. No callback address or command
/// line is transmitted. The host compares the entire ID with its registry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Handler {
    /// Exact registration snapshot.
    pub scope: Scope,
    /// Checked extension identity.
    pub owner: String,
    /// Command name local to this owner.
    pub command: String,
}

/// The only allowed uses of newly entered credentials.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    /// Probe a provider without writing anything.
    Test,
    /// Query the approved directory without saving a key.
    Directory,
    /// Persist this credential after explicit approval.
    Save,
}

/// Inbound only. Never send back a submitted key or a stored credential.
/// Intentionally lacks a debug representation.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Credential {
    /// Exact view on which the action was authorized.
    pub scope: Scope,
    /// Reviewed provider or directory ID, never a caller-supplied URL.
    pub target: String,
    /// The one action requested.
    pub purpose: Purpose,
    /// Deliberately entered key for this action alone.
    pub key: String,
}

#[cfg(test)]
mod tests;
