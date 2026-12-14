//! Process-global registry of tool calls that are currently executing.
//!
//! Why this exists: the "missing tool output" repair paths treat an assistant
//! `tool_use` with no matching `tool_result` as evidence of an interrupted
//! turn and insert a synthetic placeholder result. That inference is wrong
//! while the tool is *still running*. A confirmed production wedge
//! (session_clover_1785560899476): a 106s `bash` call was mid-flight when a
//! scheduled-task wakeup drove another turn on the same session. Repair
//! injected a placeholder result, the real output landed 28s later as a second
//! `tool_result` for the same `tool_use_id`, and Anthropic then rejected every
//! subsequent request with:
//!
//! ```text
//! unexpected `tool_use_id` found in `tool_result` blocks: <id>
//! ```
//!
//! leaving the session permanently unsendable. Repair must therefore skip any
//! tool call that is still executing; its real result is on the way.
//!
//! `Registry::execute` registers each call here for the duration of its
//! execution via an RAII guard, so entries can never leak past a panic,
//! cancellation, or early return.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{LazyLock, Mutex};

#[path = "../inflight/key.rs"]
mod key;
use key::key;
type Call = (String, String);

/// How many started tool call ids the ledger remembers.
const STARTED_CAPACITY: usize = 8192;

/// Tool calls this process has begun executing, oldest first.
///
/// A turn that ends with a `tool_use` but no `tool_result` can mean the tool
/// never started or that it was cut off mid-run. Only this ledger can tell the
/// two apart, so the placeholder result never claims more than is known.
#[derive(Default)]
struct StartedLedger {
    order: VecDeque<Call>,
    seen: HashSet<Call>,
}

impl StartedLedger {
    fn record(&mut self, call: &Call) {
        if !self.seen.insert(call.clone()) {
            return;
        }
        self.order.push_back(call.clone());
        while self.order.len() > STARTED_CAPACITY {
            if let Some(oldest) = self.order.pop_front() {
                self.seen.remove(&oldest);
            }
        }
    }
}

static STARTED: LazyLock<Mutex<StartedLedger>> = LazyLock::new(Mutex::default);

/// True when this process began executing `tool_call_id` in this session.
pub fn was_tool_started(session: &str, tool_call_id: &str) -> bool {
    STARTED
        .lock()
        .map(|ledger| ledger.seen.contains(&key(session, tool_call_id)))
        .unwrap_or(false)
}

/// Reference counts per session and tool_call_id. A count (rather than a set) keeps the
/// registry correct if the same id is somehow executed concurrently, e.g. a
/// retry racing the original.
static IN_FLIGHT: LazyLock<Mutex<HashMap<Call, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// RAII registration for one executing tool call.
pub struct InFlightToolGuard {
    call: Call,
}

impl Drop for InFlightToolGuard {
    fn drop(&mut self) {
        let Ok(mut map) = IN_FLIGHT.lock() else {
            return;
        };
        if let Some(count) = map.get_mut(&self.call) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.call);
            }
        }
    }
}

/// Mark `tool_call_id` as executing until the returned guard is dropped.
/// Empty ids are not tracked (nothing can match them during repair).
pub fn mark_tool_in_flight(session: &str, tool_call_id: &str) -> Option<InFlightToolGuard> {
    if tool_call_id.is_empty() {
        return None;
    }
    let call = key(session, tool_call_id);
    if let Ok(mut ledger) = STARTED.lock() {
        ledger.record(&call);
    }
    let mut map = IN_FLIGHT.lock().ok()?;
    *map.entry(call.clone()).or_insert(0) += 1;
    Some(InFlightToolGuard { call })
}

/// True while a tool call with this id is executing in this session.
pub fn is_tool_in_flight(session: &str, tool_call_id: &str) -> bool {
    IN_FLIGHT
        .lock()
        .map(|map| map.contains_key(&key(session, tool_call_id)))
        .unwrap_or(false)
}

/// Number of tool calls currently executing (diagnostics only).
pub fn in_flight_tool_count() -> usize {
    IN_FLIGHT.lock().map(|map| map.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_tracks_and_releases() {
        let id = "toolu_inflight_test_basic";
        assert!(!is_tool_in_flight("test", id));
        {
            let _guard = mark_tool_in_flight("test", id).expect("guard");
            assert!(is_tool_in_flight("test", id));
        }
        assert!(!is_tool_in_flight("test", id));
    }

    #[test]
    fn nested_guards_release_only_after_the_last_one() {
        let id = "toolu_inflight_test_nested";
        let outer = mark_tool_in_flight("test", id).expect("guard");
        let inner = mark_tool_in_flight("test", id).expect("guard");
        assert!(is_tool_in_flight("test", id));
        drop(inner);
        assert!(
            is_tool_in_flight("test", id),
            "one registration still outstanding"
        );
        drop(outer);
        assert!(!is_tool_in_flight("test", id));
    }

    #[test]
    fn started_calls_stay_known_after_they_finish() {
        let id = "toolu_inflight_test_started";
        assert!(!was_tool_started("test", id));
        drop(mark_tool_in_flight("test", id).expect("guard"));
        assert!(was_tool_started("test", id));
        assert!(!was_tool_started("another-session", id));
        assert!(!is_tool_in_flight("test", id));
    }

    #[test]
    fn started_ledger_forgets_the_oldest_ids_first() {
        let mut ledger = StartedLedger::default();
        for n in 0..=STARTED_CAPACITY {
            ledger.record(&key("test", &format!("call-{n}")));
        }
        assert!(!ledger.seen.contains(&key("test", "call-0")));
        assert!(ledger.seen.contains(&key("test", "call-1")));
        assert_eq!(ledger.seen.len(), STARTED_CAPACITY);
    }

    #[test]
    fn empty_ids_are_not_tracked() {
        assert!(mark_tool_in_flight("test", "").is_none());
        assert!(!is_tool_in_flight("test", ""));
    }

    #[test]
    fn serverless_same_call_id_is_independent_across_sessions() {
        let a = "alpha::shared";
        let b = "beta::shared";
        let id = "call::common";
        let first = mark_tool_in_flight(a, id).unwrap();
        assert!(!is_tool_in_flight(b, id));
        assert!(!is_tool_in_flight("alpha::other", id));
        let second = mark_tool_in_flight(b, id).unwrap();
        drop(first);
        assert!(!is_tool_in_flight(a, id));
        assert!(is_tool_in_flight(b, id));
        drop(second);
        assert!(!is_tool_in_flight(b, id));
    }
}
