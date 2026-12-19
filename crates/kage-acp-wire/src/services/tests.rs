use serde_json::{Value, from_value, json, to_value};

use super::*;

fn exchange(offer: Option<Value>, answer: Option<Value>, plugin_host: bool) -> Negotiated {
    let mut request = json!({"protocolVersion":1,"clientCapabilities":{"fs":{},"terminal":false}});
    let mut response = json!({"protocolVersion":1,"agentCapabilities":{},"authMethods":[]});
    if let Some(value) = offer {
        request["clientCapabilities"]["_meta"]["kage"]["services"] = value;
    }
    if plugin_host {
        request["clientCapabilities"]["_meta"]["kage"]["pluginHost"] = json!(true);
    }
    if let Some(value) = answer {
        response["_meta"]["kage"]["services"] = value;
    }
    let client = from_value::<InitializeRequest>(request).unwrap();
    let agent = from_value::<InitializeResponse>(response).unwrap();
    let client = from_value(to_value(client).unwrap()).unwrap();
    let agent = from_value(to_value(agent).unwrap()).unwrap();
    negotiate(&client, &agent)
}

fn full() -> Value {
    json!({"schema":1,"writer":true,"credentials":true,"descriptor":1,"handlers":true})
}

#[test]
fn legacy_or_unknown_services_leave_base_acp_available_without_writes() {
    for old in [
        None,
        Some(json!({})),
        Some(json!({"schema":7,"writer":true})),
        Some(json!({"schema":1,"writer":"yes"})),
        Some(json!([1, true, true, 1, true])),
    ] {
        for negotiated in [
            exchange(old.clone(), Some(full()), true),
            exchange(Some(full()), old, true),
            exchange(None, None, true),
        ] {
            for service in [
                Service::Writer,
                Service::Probe,
                Service::Save,
                Service::Descriptor,
                Service::Install,
                Service::Handler,
                Service::ClientHost,
            ] {
                assert!(negotiated.require(service).unwrap_err().contains("Upgrade"));
            }
        }
    }
    let client: InitializeRequest = from_value(json!({"protocolVersion":1})).unwrap();
    assert_eq!(
        to_value(client).unwrap(),
        json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}})
    );
}

#[test]
fn reverse_handlers_need_plugin_host_and_a_compatible_descriptor() {
    let both = exchange(Some(full()), Some(full()), false);
    assert!(both.require(Service::Handler).is_ok());
    assert!(both.require(Service::ClientHost).is_err());
    assert!(
        exchange(Some(full()), Some(full()), true)
            .require(Service::ClientHost)
            .is_ok()
    );
    let mut unsupported = full();
    unsupported["descriptor"] = json!(2);
    let peer = exchange(Some(unsupported), Some(full()), true);
    assert!(peer.require(Service::Handler).is_err());
    assert!(peer.require(Service::Install).is_err());
    assert!(peer.require(Service::Writer).is_ok());
}

#[test]
fn credential_probe_capability_does_not_grant_save() {
    let probe = json!({"schema":1,"credentials":true});
    for peer in [
        exchange(Some(full()), Some(probe.clone()), false),
        exchange(Some(probe), Some(full()), false),
    ] {
        assert!(peer.require(Service::Probe).is_ok());
        assert!(peer.require(Service::Save).is_err());
    }
    let writer = json!({"schema":1,"writer":true});
    let peer = exchange(Some(writer), Some(full()), true);
    assert!(peer.require(Service::Writer).is_ok());
    assert!(peer.require(Service::Save).is_err());
    assert!(peer.require(Service::Probe).is_err());
}

#[test]
fn scoped_requests_never_accept_legacy_callbacks_or_scripts() {
    let scope = json!({"sessionId":"s","attachId":7,"expectedRevision":"revision-2"});
    let command = json!({"scope":scope,"owner":"notes","command":"append"});
    let handler: Handler = from_value(command.clone()).unwrap();
    assert_eq!(to_value(handler).unwrap(), command);
    let edit = json!({"scope":scope,"optionPath":["ui","mouse"],"value":false});
    let request: Edit = from_value(edit.clone()).unwrap();
    assert_eq!(to_value(request).unwrap(), edit);
    assert!(from_value::<crate::OptionSetRequest>(edit.clone()).is_err());
    assert!(from_value::<crate::ConfigSetRequest>(edit).is_err());
    for old in [
        json!({"name":"mouse","value":false}),
        json!({"id":13}),
        json!({"path":"p.lua"}),
        json!({"url":"https://example.invalid/old.lua"}),
        json!({"scope":scope,"owner":"notes","command":"append","lua":1}),
    ] {
        assert!(from_value::<Handler>(old.clone()).is_err());
        assert!(from_value::<Edit>(old.clone()).is_err());
        assert!(from_value::<Credential>(old).is_err());
    }
    for field in ["expectedRevision", "attachId", "sessionId"] {
        let mut stale = command.clone();
        stale["scope"].as_object_mut().unwrap().remove(field);
        assert!(from_value::<Handler>(stale).is_err());
    }
}
