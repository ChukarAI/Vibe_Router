//! Round-robin combo rotation state: which member of a
//! `strategy = "round_robin"` combo starts the next request,
//! and how many consecutive successes it has recorded toward
//! its sticky batch.
//!
//! Semantics (the contract the driver implements):
//!
//! * **Counting is at completion, ordering at dispatch.** A
//!   request reads the cursor when its candidate chain is
//!   ordered; the batch count moves only when a request
//!   *succeeds* (the driver returns a served response — a
//!   non-streaming 2xx or an opened stream). Concurrent
//!   in-flight requests therefore share the same starting
//!   member, and under concurrency a member can serve more
//!   than `sticky_limit` requests before rotation takes
//!   effect for new dispatches. There is no dispatch
//!   reservation to roll back on failure or cancellation.
//! * **Successes only.** A failure never consumes the batch
//!   and never moves the cursor by itself. When a request
//!   fails over and a later member serves, that serving
//!   member becomes the current one with a count of 1: the
//!   cursor follows whoever actually serves, so a member
//!   that is down or cooling does not hold rotation hostage
//!   while the next member bears all the load. The same
//!   rule covers a member skipped by a gate (cooldown,
//!   capability demotion, budget): the server becomes
//!   current.
//! * **Batch advance.** When the current member's
//!   consecutive-success count reaches `sticky_limit`, the
//!   cursor advances to the next declared member (wrapping)
//!   and the count resets to 0. Lowering `sticky_limit` in
//!   config takes effect at the next recorded success (the
//!   `>=` comparison), never mid-request.
//! * **Identity, not index.** The cursor stores the member's
//!   `provider/model` id. A config reload that reorders
//!   members keeps the cursor on the same member; one that
//!   removes the cursor member (or the whole combo) clamps
//!   safely: ordering falls back to the first declared
//!   member and the next success rewrites the state. No
//!   index can go out of bounds because no index is stored.
//! * **In-memory only.** A restart forgets every cursor and
//!   rotation starts again at the first declared member,
//!   like affinity pins and health. A config reload keeps
//!   the store (it is a fact about recent traffic).
//!
//! Entries are bounded: at most [`MAX_ROTATION_ENTRIES`]
//! combos are tracked, evicting the least recently inserted
//! cursor. An evicted combo simply restarts rotation at its
//! first member, exactly like a restart.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

/// Bound on tracked round-robin combos. Far above any sane
/// declared-combo count; it exists so runtime combo creation
/// cannot grow the map without limit.
pub const MAX_ROTATION_ENTRIES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RotationState {
    /// Member the next request starts at.
    current: String,
    /// Consecutive successes recorded on `current` toward
    /// the sticky batch. Reset to 0 when rotation advances.
    successes: u32,
}

/// Per-combo rotation cursors, shared across router
/// generations by the server (like the affinity store).
#[derive(Debug, Default)]
pub struct ComboRotationStore {
    inner: Mutex<RotationInner>,
}

#[derive(Debug, Default)]
struct RotationInner {
    states: HashMap<String, RotationState>,
    /// Insertion order of `states` keys, for bounded
    /// eviction. Re-recording an existing combo does not
    /// refresh its position: eviction only matters under
    /// pathological combo churn, where any victim is fine.
    insertion_order: VecDeque<String>,
}

impl ComboRotationStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Index into `members` (declared order) the next
    /// request to `combo` should start at: the cursor
    /// member's position, or 0 when there is no state yet
    /// (fresh start / restart) or the cursor member is no
    /// longer declared (removed or renamed on reload — the
    /// clamp). Pure read: ordering a request, and the
    /// advisory `count_tokens` head selection, never mutate
    /// rotation state.
    pub fn start_index(&self, combo: &str, members: &[String]) -> usize {
        let inner = self.inner.lock().expect("rotation store poisoned");
        let Some(state) = inner.states.get(combo) else {
            return 0;
        };
        members
            .iter()
            .position(|m| m == &state.current)
            .unwrap_or(0)
    }

    /// Record one served request: `served` (a member of
    /// `members`, declared order) succeeded for `combo`
    /// under a sticky batch of `sticky_limit`. The serving
    /// member becomes current (count +1 when it already was,
    /// else 1); reaching the batch advances the cursor to
    /// the next declared member, wrapping, with the count
    /// reset. A `served` id outside `members` is ignored —
    /// it cannot be ordered or advanced from.
    pub fn record_success(&self, combo: &str, members: &[String], served: &str, sticky_limit: u32) {
        let Some(pos) = members.iter().position(|m| m == served) else {
            return;
        };
        let mut inner = self.inner.lock().expect("rotation store poisoned");
        if !inner.states.contains_key(combo) {
            while inner.states.len() >= MAX_ROTATION_ENTRIES {
                match inner.insertion_order.pop_front() {
                    Some(evicted) => {
                        inner.states.remove(&evicted);
                    }
                    None => break,
                }
            }
            inner.insertion_order.push_back(combo.to_string());
        }
        let state = inner
            .states
            .entry(combo.to_string())
            .or_insert_with(|| RotationState {
                current: served.to_string(),
                successes: 0,
            });
        if state.current == served {
            state.successes = state.successes.saturating_add(1);
        } else {
            state.current = served.to_string();
            state.successes = 1;
        }
        if state.successes >= sticky_limit.max(1) {
            state.current = members[(pos + 1) % members.len()].clone();
            state.successes = 0;
        }
    }

    /// Drop `combo`'s cursor entirely (combo deleted,
    /// wave 52 audit): a later combo reusing the name
    /// starts at its first declared member instead of
    /// inheriting the deleted combo's position.
    pub fn remove(&self, combo: &str) {
        let mut inner = self.inner.lock().expect("rotation store poisoned");
        inner.states.remove(combo);
        inner.insertion_order.retain(|name| name != combo);
    }

    /// Current cursor for `combo` as `(member, successes)`,
    /// for tests and operator surfaces. `None` when the
    /// combo has recorded no success yet.
    pub fn cursor(&self, combo: &str) -> Option<(String, u32)> {
        let inner = self.inner.lock().expect("rotation store poisoned");
        inner
            .states
            .get(combo)
            .map(|s| (s.current.clone(), s.successes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn members() -> Vec<String> {
        vec!["a/x".into(), "b/y".into(), "c/z".into()]
    }

    #[test]
    fn sticky_batch_advances_after_limit_successes_and_wraps() {
        let store = ComboRotationStore::new();
        let m = members();
        // Fresh store (restart): start at the first member.
        assert_eq!(store.start_index("spread", &m), 0);
        assert_eq!(store.cursor("spread"), None);
        // Batch of 3 on a/x, then b/y, then c/z, then wrap.
        for (served, next_start) in [
            ("a/x", 0),
            ("a/x", 0),
            ("a/x", 1),
            ("b/y", 1),
            ("b/y", 1),
            ("b/y", 2),
            ("c/z", 2),
            ("c/z", 2),
            ("c/z", 0),
        ] {
            store.record_success("spread", &m, served, 3);
            assert_eq!(
                store.start_index("spread", &m),
                next_start,
                "after {served} served"
            );
        }
    }

    #[test]
    fn sticky_limit_one_rotates_per_success() {
        let store = ComboRotationStore::new();
        let m = members();
        store.record_success("spread", &m, "a/x", 1);
        assert_eq!(store.start_index("spread", &m), 1);
        store.record_success("spread", &m, "b/y", 1);
        assert_eq!(store.start_index("spread", &m), 2);
        store.record_success("spread", &m, "c/z", 1);
        assert_eq!(store.start_index("spread", &m), 0, "wraps");
    }

    #[test]
    fn failover_success_moves_cursor_without_consuming_failed_batch() {
        let store = ComboRotationStore::new();
        let m = members();
        // Two successes on a/x (batch 3), then a/x fails and
        // b/y serves the failover: b/y becomes current with
        // count 1 — the failure consumed nothing, and a/x's
        // partial batch does not carry over.
        store.record_success("spread", &m, "a/x", 3);
        store.record_success("spread", &m, "a/x", 3);
        store.record_success("spread", &m, "b/y", 3);
        assert_eq!(store.cursor("spread"), Some(("b/y".into(), 1)));
        assert_eq!(store.start_index("spread", &m), 1);
        // Two more b/y successes complete its batch.
        store.record_success("spread", &m, "b/y", 3);
        store.record_success("spread", &m, "b/y", 3);
        assert_eq!(store.cursor("spread"), Some(("c/z".into(), 0)));
    }

    #[test]
    fn removed_cursor_member_clamps_to_first_and_recovers() {
        let store = ComboRotationStore::new();
        let m = members();
        store.record_success("spread", &m, "b/y", 3);
        assert_eq!(store.start_index("spread", &m), 1);
        // Reload removes b/y: ordering clamps to the first
        // declared member, no panic, no stale index.
        let shrunk = vec!["a/x".to_string(), "c/z".to_string()];
        assert_eq!(store.start_index("spread", &shrunk), 0);
        // The next success rewrites the state against the new
        // member list; advancing wraps over the shrunk list.
        store.record_success("spread", &shrunk, "c/z", 1);
        assert_eq!(store.cursor("spread"), Some(("a/x".into(), 0)));
        // A served id outside the member list is ignored.
        store.record_success("spread", &shrunk, "gone/model", 1);
        assert_eq!(store.cursor("spread"), Some(("a/x".into(), 0)));
        // Reordering members keeps the cursor on its member.
        let reordered = vec!["c/z".to_string(), "a/x".to_string()];
        assert_eq!(store.start_index("spread", &reordered), 1);
    }

    #[test]
    fn lowered_sticky_limit_takes_effect_at_next_success() {
        let store = ComboRotationStore::new();
        let m = members();
        for _ in 0..5 {
            store.record_success("spread", &m, "a/x", 10);
        }
        assert_eq!(store.cursor("spread"), Some(("a/x".into(), 5)));
        // Config reload lowers the batch to 3: the count is
        // already past it, so the next success advances.
        store.record_success("spread", &m, "a/x", 3);
        assert_eq!(store.cursor("spread"), Some(("b/y".into(), 0)));
    }

    #[test]
    fn single_member_combo_stays_put() {
        let store = ComboRotationStore::new();
        let m = vec!["a/x".to_string()];
        store.record_success("solo", &m, "a/x", 1);
        assert_eq!(store.start_index("solo", &m), 0);
        assert_eq!(store.cursor("solo"), Some(("a/x".into(), 0)));
    }

    #[test]
    fn remove_drops_cursor_and_insertion_slot() {
        let store = ComboRotationStore::new();
        let m = members();
        store.record_success("spread", &m, "b/y", 3);
        assert_eq!(store.start_index("spread", &m), 1);
        store.remove("spread");
        assert_eq!(store.cursor("spread"), None);
        assert_eq!(store.start_index("spread", &m), 0);
        // Removing an unknown combo is a no-op; recording
        // again after removal starts fresh.
        store.remove("spread");
        store.record_success("spread", &m, "a/x", 3);
        assert_eq!(store.cursor("spread"), Some(("a/x".into(), 1)));
    }

    #[test]
    fn entries_are_bounded_by_eviction() {
        let store = ComboRotationStore::new();
        let m = members();
        for i in 0..(MAX_ROTATION_ENTRIES + 2) {
            store.record_success(&format!("combo-{i}"), &m, "a/x", 3);
        }
        // The oldest cursors were evicted (restart-at-first
        // semantics); the newest survive.
        assert_eq!(store.cursor("combo-0"), None);
        assert_eq!(store.cursor("combo-1"), None);
        assert!(store
            .cursor(&format!("combo-{}", MAX_ROTATION_ENTRIES + 1))
            .is_some());
    }
}
