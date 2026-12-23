//! Optional typed display details on tool content. Both initialization
//! messages must opt in, independently of the native host services.
//!
//! Tool content always carries its canonical text as an ordinary text
//! block. When both peers agreed, the same block may also carry details
//! under `_meta.kage.display`. A peer that did not agree never needs to
//! know that they exist.

use serde::{Deserialize, Serialize};

use crate::services::kage_peers;
use crate::{InitializeRequest, InitializeResponse};

/// Version of the display details this crate negotiates.
pub const VERSION: u32 = 1;

/// One side's offer to exchange display details.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    /// Version of the display details the side reads or writes.
    pub version: u32,
}

/// Whether both endpoints offered [`VERSION`] on a compatible base ACP
/// handshake. A missing, malformed or different offer on either side
/// leaves tool content as plain text and does not affect base ACP.
#[must_use]
pub fn negotiate(request: &InitializeRequest, response: &InitializeResponse) -> bool {
    let supported = Some(Offer { version: VERSION });
    kage_peers(request, response)
        .is_some_and(|(client, agent)| client.display == supported && agent.display == supported)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, from_str, json};

    use super::*;
    use crate::services::{self, Service};

    /// Parses both initialization messages from text, as a peer does.
    fn exchange(client: &Value, agent: &Value) -> (InitializeRequest, InitializeResponse) {
        exchange_versions(1, client, 1, agent)
    }

    fn exchange_versions(
        asked: i64,
        client: &Value,
        answered: i64,
        agent: &Value,
    ) -> (InitializeRequest, InitializeResponse) {
        let request = json!({
            "protocolVersion": asked,
            "clientCapabilities": {"terminal": true, "_meta": {"kage": client}},
        });
        let response = json!({
            "protocolVersion": answered,
            "agentCapabilities": {"loadSession": true},
            "_meta": {"kage": agent},
        });
        (
            from_str(&request.to_string()).unwrap(),
            from_str(&response.to_string()).unwrap(),
        )
    }

    fn agreed(client: &Value, agent: &Value) -> bool {
        let (request, response) = exchange(client, agent);
        negotiate(&request, &response)
    }

    #[test]
    fn display_needs_the_supported_version_from_both_peers() {
        let offer = json!({"display": {"version": VERSION}});
        assert!(agreed(&offer, &offer));
        for other in [
            json!({}),
            json!({"display": null}),
            json!({"display": true}),
            json!({"display": [1]}),
            json!({"display": {}}),
            json!({"display": {"version": "1"}}),
            json!({"display": {"version": -1}}),
            json!({"display": {"version": 0}}),
            json!({"display": {"version": 2}}),
        ] {
            assert!(!agreed(&offer, &other), "{other}");
            assert!(!agreed(&other, &offer), "{other}");
            assert!(!agreed(&other, &other), "{other}");
        }
    }

    #[test]
    fn a_malformed_display_offer_leaves_the_rest_of_the_handshake() {
        let broken = json!({"display": {"version": {}}, "pluginHost": true, "cwd": "/w"});
        let (request, response) = exchange(&broken, &broken);
        assert!(request.client_capabilities.terminal);
        assert!(request.client_capabilities.hosts_plugins());
        assert!(response.agent_capabilities.load_session);
        let agent = response.meta.unwrap().kage.unwrap();
        assert_eq!(agent.cwd.as_deref(), Some("/w"));
    }

    #[test]
    fn display_needs_a_compatible_base_protocol() {
        let offer = json!({"display": {"version": VERSION}});
        for (asked, answered, compatible) in
            [(1, 1, true), (2, 1, true), (0, 1, false), (2, 2, false)]
        {
            let (request, response) = exchange_versions(asked, &offer, answered, &offer);
            assert_eq!(
                negotiate(&request, &response),
                compatible,
                "{asked} {answered}"
            );
        }
    }

    #[test]
    fn display_and_native_services_are_agreed_separately() {
        let display = json!({"display": {"version": VERSION}, "pluginHost": true});
        let native = json!({
            "services": {"schema": 1, "writer": true, "descriptor": 1, "handlers": true},
            "pluginHost": true,
        });

        let (request, response) = exchange(&display, &display);
        assert!(negotiate(&request, &response));
        let granted = services::negotiate(&request, &response);
        assert!(granted.require(Service::Writer).is_err());
        assert!(granted.require(Service::ClientHost).is_err());

        let (request, response) = exchange(&native, &native);
        assert!(!negotiate(&request, &response));
        let granted = services::negotiate(&request, &response);
        assert!(granted.require(Service::Writer).is_ok());
        assert!(granted.require(Service::ClientHost).is_ok());
    }
}
