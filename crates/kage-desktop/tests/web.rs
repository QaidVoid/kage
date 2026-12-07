//! Pure tests for the browser entry's handshake helpers.
//!
//! The helpers live in `src/web.rs`, which the library compiles only for
//! wasm. Including the file here compiles its non-wasm part on the native
//! test target, so the URL and token rules are checked without a browser.

#[path = "../src/web.rs"]
mod web;

use web::{Handshake, HandshakeError};

#[test]
fn parses_a_plain_ws_endpoint() {
    let handshake = Handshake::parse("ws://127.0.0.1:7777/acp", "secret-token")
        .expect("a loopback ws endpoint is accepted");
    assert_eq!(handshake.server, "ws://127.0.0.1:7777/acp");
    assert_eq!(handshake.token, "secret-token");
}

#[test]
fn parses_a_wss_endpoint_and_trims_surrounding_space() {
    let handshake = Handshake::parse("  wss://kage.example/acp\n", "  abc123  ")
        .expect("a wss endpoint is accepted");
    assert_eq!(handshake.server, "wss://kage.example/acp");
    assert_eq!(handshake.token, "abc123");
}

#[test]
fn accepts_an_upper_case_scheme() {
    let handshake =
        Handshake::parse("WSS://kage.example/acp", "abc").expect("schemes are case-insensitive");
    assert_eq!(handshake.server, "WSS://kage.example/acp");
}

#[test]
fn refuses_a_blank_server() {
    assert_eq!(
        Handshake::parse("   ", "abc"),
        Err(HandshakeError::EmptyServer)
    );
}

#[test]
fn refuses_a_blank_token() {
    assert_eq!(
        Handshake::parse("ws://127.0.0.1:7777/acp", "\t "),
        Err(HandshakeError::EmptyToken)
    );
}

#[test]
fn refuses_a_plain_http_url() {
    assert_eq!(
        Handshake::parse("https://127.0.0.1:7777/acp", "abc"),
        Err(HandshakeError::NotWebSocket)
    );
}

#[test]
fn refuses_a_websocket_scheme_without_a_host() {
    assert_eq!(
        Handshake::parse("ws:///acp", "abc"),
        Err(HandshakeError::NotWebSocket)
    );
    assert_eq!(
        Handshake::parse("ws://", "abc"),
        Err(HandshakeError::NotWebSocket)
    );
}

#[test]
fn canvas_id_matches_the_page_contract() {
    assert_eq!(web::CANVAS_ID, "kage-canvas");
}

#[test]
fn token_subprotocol_carries_the_prefix_and_token() {
    assert_eq!(web::token_subprotocol("abc123"), "kage.abc123");
    assert_eq!(web::token_subprotocol(""), "kage.");
}

#[test]
fn handshake_error_messages_name_the_problem() {
    assert_eq!(
        HandshakeError::EmptyServer.to_string(),
        "enter the server URL"
    );
    assert_eq!(HandshakeError::EmptyToken.to_string(), "enter the token");
    assert_eq!(
        HandshakeError::NotWebSocket.to_string(),
        "the server URL must start with ws:// or wss://"
    );
}
