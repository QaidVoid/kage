//! The keys and tokens kage holds, kept out of what the model reads.
//!
//! Whatever loads a credential calls [`register`]. Everything a tool
//! returns goes through [`redact`] or [`redact_json`], so a command that
//! prints a key gives away neither to the model nor to the session file
//! more than that a key was there. Only a key printed whole is found: this
//! is a guard against accidents, not against a command that encodes one.

use std::sync::RwLock;

use serde_json::Value;

/// What stands in for a key.
pub const MASK: &str = "[redacted: a key kage holds]";

/// The shortest key that is masked. A shorter one, such as a placeholder
/// for a local server, would also match ordinary text.
const MIN_LEN: usize = 16;

/// The registered keys, longest first, so a key that holds another is
/// masked as a whole.
static KNOWN: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Mask `secret` from now on. Does nothing for one below 16 bytes.
pub fn register(secret: &str) {
    let secret = secret.trim();
    let is_known = |known: &[String]| known.iter().any(|held| held == secret);
    if secret.len() < MIN_LEN || is_known(&read()) {
        return;
    }
    let mut known = KNOWN
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !is_known(&known) {
        let at = known.partition_point(|held| held.len() >= secret.len());
        known.insert(at, secret.to_owned());
    }
}

fn read() -> std::sync::RwLockReadGuard<'static, Vec<String>> {
    KNOWN
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `text` with every registered key replaced by [`MASK`].
#[must_use]
pub fn redact(mut text: String) -> String {
    for secret in read().iter() {
        if text.contains(secret.as_str()) {
            text = text.replace(secret.as_str(), MASK);
        }
    }
    text
}

/// Whether writing `new` over the text `old` gives would replace a
/// registered key by [`MASK`], as when `new` was made from redacted text:
/// the mask stands in more places than before, and a key in fewer.
/// Calls `old` only when `new` holds the mask.
pub fn loses_key(new: &[u8], old: impl FnOnce() -> Vec<u8>) -> bool {
    let count = |text: &[u8], part: &str| {
        text.windows(part.len())
            .filter(|window| *window == part.as_bytes())
            .count()
    };
    let masks = count(new, MASK);
    if masks == 0 {
        return false;
    }
    let old = old();
    masks > count(&old, MASK) && read().iter().any(|key| count(new, key) < count(&old, key))
}

/// [`redact`] for every string in `value`.
pub fn redact_json(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact(std::mem::take(text)),
        Value::Array(items) => items.iter_mut().for_each(redact_json),
        Value::Object(map) => map.values_mut().for_each(redact_json),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_keys_are_masked_wherever_they_stand() {
        register("sk-test-secrets-0001");
        register("sk-test-secrets-0001-and-longer");
        register("short");
        let text = redact("a sk-test-secrets-0001-and-longer, sk-test-secrets-0001 short".into());
        assert_eq!(text, format!("a {MASK}, {MASK} short"));
        assert!(loses_key(text.as_bytes(), || b"k = sk-test-secrets-0001".into()));
        assert!(!loses_key(text.as_bytes(), || b"k = other".into()));
        let one_of_two = format!("a = sk-test-secrets-0001\nb = {MASK}");
        let two = || b"a = sk-test-secrets-0001\nb = sk-test-secrets-0001".into();
        assert!(loses_key(one_of_two.as_bytes(), two));
        let mut value = serde_json::json!({ "out": ["x=sk-test-secrets-0001", 1] });
        redact_json(&mut value);
        assert_eq!(
            value,
            serde_json::json!({ "out": [format!("x={MASK}"), 1] })
        );
    }
}
