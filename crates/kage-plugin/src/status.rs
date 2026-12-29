//! Status-bar labels by key.
//!
//! The host paints the values in key order next to the built-in ones.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Shared status-map handle. The host reads it per redraw.
pub type SharedStatus = Arc<Mutex<BTreeMap<String, String>>>;

/// Construct an empty status map.
#[must_use]
pub fn shared_status() -> SharedStatus {
    Arc::new(Mutex::new(BTreeMap::new()))
}
