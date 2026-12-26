//! The coalescing rules repeated payloads follow: the newest value
//! wins per key, and a batch of deltas reaches its handler as one
//! payload. The runtime applies the queued rule while the owner thread
//! lags (`PendingNotifies`); the delta rule is the typed mapping for
//! the streaming path, which folds batches instead of firing once per
//! token. This module holds both rules in a pure form the parity
//! harness can drive on both legs.

use serde_json::json;

/// One coalesced `message_update` batch: the ordered text of every
/// delta pushed for its message id and how many deltas it folds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoalescedDeltas {
    /// The message id the deltas belong to.
    pub id: String,
    /// The deltas' ordered concatenation.
    pub text: String,
    /// How many deltas the text folds.
    pub deltas: u64,
}

impl CoalescedDeltas {
    /// The payload the typed dispatch delivers: the id, the folded
    /// text and the exact delta count.
    #[must_use]
    pub fn payload(&self) -> serde_json::Value {
        json!({ "id": self.id, "text": self.text, "deltas": self.deltas })
    }
}

/// Accumulates text deltas per message id so a lagging handler runs
/// once per batch instead of once per token: `push` folds a delta in,
/// `drain` yields the batch as one payload and clears it.
#[derive(Clone, Debug, Default)]
pub struct DeltaCoalescer {
    pending: std::collections::BTreeMap<String, (String, u64)>,
}

impl DeltaCoalescer {
    /// Fold `delta` into the pending batch of `id`.
    pub fn push(&mut self, id: &str, delta: &str) {
        let entry = self.pending.entry(id.to_owned()).or_default();
        entry.0.push_str(delta);
        entry.1 += 1;
    }

    /// Take the pending batch of `id`, if any delta was pushed since
    /// the last drain.
    pub fn drain(&mut self, id: &str) -> Option<CoalescedDeltas> {
        let (text, deltas) = self.pending.remove(id)?;
        Some(CoalescedDeltas {
            id: id.to_owned(),
            text,
            deltas,
        })
    }
}

/// Keep the newest entry per key in first-appearance key order. This
/// is the pure form of the queued-notify rule: a later payload for an
/// already queued key replaces the stale one instead of queueing
/// another copy, so the key delivers once with the newest payload.
#[must_use]
pub fn coalesce_by_key<K: Eq + Clone + std::hash::Hash, V: Clone>(
    entries: &[(K, V)],
) -> Vec<(K, V)> {
    let mut out: Vec<(K, V)> = Vec::new();
    let mut slots: std::collections::HashMap<K, usize> = std::collections::HashMap::new();
    for (key, value) in entries {
        if let Some(&slot) = slots.get(key) {
            out[slot].1 = value.clone();
        } else {
            slots.insert(key.clone(), out.len());
            out.push((key.clone(), value.clone()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_spanning_deltas_drains_one_payload() {
        let mut coalescer = DeltaCoalescer::default();
        for delta in ["he", "llo ", "wo"] {
            coalescer.push("m1", delta);
        }
        let drained = coalescer.drain("m1").expect("a pushed batch drains");
        assert_eq!(drained.text, "hello wo");
        assert_eq!(drained.deltas, 3);
        assert_eq!(
            drained.payload(),
            serde_json::json!({ "id": "m1", "text": "hello wo", "deltas": 3 })
        );
        assert!(coalescer.drain("m1").is_none(), "the batch is spent");
    }

    #[test]
    fn totals_survive_sequential_drains() {
        let mut coalescer = DeltaCoalescer::default();
        coalescer.push("m1", "a");
        coalescer.push("m1", "b");
        let first = coalescer.drain("m1").expect("first batch");
        coalescer.push("m1", "c");
        let second = coalescer.drain("m1").expect("second batch");
        assert_eq!(format!("{}{}", first.text, second.text), "abc");
        assert_eq!(first.deltas + second.deltas, 3);
    }

    #[test]
    fn deltas_coalesce_in_isolation_per_id() {
        let mut coalescer = DeltaCoalescer::default();
        coalescer.push("m1", "a");
        coalescer.push("m2", "b");
        let first = coalescer.drain("m1").expect("m1 batch");
        let second = coalescer.drain("m2").expect("m2 batch");
        assert_eq!((first.text.as_str(), second.text.as_str()), ("a", "b"));
        assert!(coalescer.drain("m1").is_none());
        assert!(coalescer.drain("m2").is_none());
    }

    #[test]
    fn queued_repeats_keep_the_newest_payload_per_key() {
        let entries = [
            (("t", "s1", Some(1_u64)), "one"),
            (("t", "s2", None), "two"),
            (("t", "s1", Some(1)), "newest"),
        ];
        let survivors = coalesce_by_key(&entries);
        assert_eq!(
            survivors,
            vec![(("t", "s1", Some(1)), "newest"), (("t", "s2", None), "two"),]
        );
    }

    #[test]
    fn the_queued_rule_matches_the_runtime_pending_map() {
        // The runtime queues into a map keyed by event and invocation,
        // so a repeat insert replaces the stale payload and the
        // surviving keys are exactly the distinct ones.
        let entries = vec![
            (("t", "s1", Some(1_u64)), "one"),
            (("t", "s1", Some(1)), "two"),
            (("t", "s1", Some(1)), "three"),
            (("t", "s2", Some(1)), "other"),
        ];
        let mut pending = std::collections::HashMap::new();
        for (key, payload) in &entries {
            pending.insert(*key, *payload);
        }
        let survivors = coalesce_by_key(&entries);
        assert_eq!(survivors.len(), pending.len());
        for (key, payload) in &survivors {
            assert_eq!(pending.get(key), Some(payload));
        }
    }
}
