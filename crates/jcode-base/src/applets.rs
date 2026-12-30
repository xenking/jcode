//! Persistence for agent-mounted applet instances, one file per session at
//! `~/.jcode/agent_applets/<session_id>.json`.
use anyhow::{Context, Result, anyhow, bail};
pub use jcode_applet_types::agent::{self, AgentApplets};
use jcode_applet_types::{
    Document, Instance, Limits, PatchOp, Placement, apply_patch, validate_document,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// Maximum agent applet instances kept per session.
pub const MAX_INSTANCES_PER_SESSION: usize = 64;

static LOCK: Mutex<()> = Mutex::new(());

#[derive(Default, Deserialize, Serialize)]
struct StoredApplets {
    #[serde(flatten)]
    snapshot: AgentApplets,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    owner_waits: BTreeMap<String, OwnerWait>,
}

/// A tool call waiting for the owner's first action on an instance. It lives
/// in the waiting session's store, keyed by the instance id where it is shown.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct OwnerWait {
    pub call_id: String,
    pub deadline_ms: i64,
    pub outcome: OwnerWaitOutcome,
    /// The session that shows the instance when it is not the waiting one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_in: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub enum OwnerWaitOutcome {
    #[default]
    Pending,
    Answered(String),
    Closed,
    Expired,
}

impl OwnerWait {
    pub fn new(call_id: String, deadline_ms: i64) -> Self {
        Self {
            call_id,
            deadline_ms,
            outcome: OwnerWaitOutcome::Pending,
            shown_in: None,
        }
    }

    fn pending_at(&self, now_ms: i64) -> bool {
        matches!(self.outcome, OwnerWaitOutcome::Pending) && self.deadline_ms > now_ms
    }
}

pub enum ActionRoute {
    /// Wake `session_id`, the session that mounted the instance, with `message`.
    Notify {
        session_id: String,
        message: String,
    },
    OwnerWait,
}

/// Where an agent's applet lives: the session whose Desktop shows it and the
/// session whose tool calls mount it and receive its actions. They differ for
/// a worker's card shown in its swarm root, where the instance id is prefixed
/// with a tag of the worker so workers' ids never collide.
#[derive(Clone, Copy, Debug)]
pub struct Home<'a> {
    pub shown_in: &'a str,
    pub requester: &'a str,
}

impl<'a> Home<'a> {
    pub fn own(session_id: &'a str) -> Self {
        Self {
            shown_in: session_id,
            requester: session_id,
        }
    }

    pub fn is_forwarded(&self) -> bool {
        self.shown_in != self.requester
    }

    pub fn owns(&self, snapshot: &AgentApplets, id: &str) -> bool {
        snapshot
            .requesters
            .get(id)
            .map_or(self.shown_in, String::as_str)
            == self.requester
    }

    /// The id an instance has where it is shown.
    pub fn shown_id(&self, id: &str) -> String {
        if self.is_forwarded() {
            format!("{}.{id}", requester_tag(self.requester))
        } else {
            id.to_owned()
        }
    }

    /// The id the requester knows for an instance shown under `shown_id`.
    pub fn local_id<'b>(&self, shown_id: &'b str) -> &'b str {
        if self.is_forwarded() {
            shown_id
                .strip_prefix(&requester_tag(self.requester))
                .and_then(|rest| rest.strip_prefix('.'))
                .unwrap_or(shown_id)
        } else {
            shown_id
        }
    }
}

/// A stable 8-hex tag of a session id (FNV-1a), so a worker finds its
/// forwarded instances again after a restart.
fn requester_tag(session_id: &str) -> String {
    let hash = session_id.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    format!("w{hash:08x}")
}

fn state_file(session_id: &str) -> Result<PathBuf> {
    if session_id.is_empty() || session_id.contains(['/', '\\']) || session_id.starts_with('.') {
        bail!("invalid session id for applets: {session_id:?}");
    }
    Ok(crate::storage::jcode_dir()?
        .join("agent_applets")
        .join(format!("{session_id}.json")))
}

fn load(session_id: &str) -> Result<StoredApplets> {
    let path = state_file(session_id)?;
    if !path.exists() {
        return Ok(StoredApplets::default());
    }
    crate::storage::read_json(&path)
}

fn save(session_id: &str, state: &StoredApplets) -> Result<()> {
    let path = state_file(session_id)?;
    if state.snapshot.instances.is_empty() && state.owner_waits.is_empty() {
        if path.exists() {
            std::fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        }
        return Ok(());
    }
    if state.owner_waits.is_empty() {
        crate::storage::write_json_fast(&path, state)
    } else {
        crate::storage::write_json_secret(&path, state)
    }
}

fn validate(doc: &Document) -> Result<()> {
    validate_document(doc, &agent::manifest(), &Limits::default())
        .map_err(|e| anyhow!("invalid applet document: {e}"))
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("instance id must be 1-64 chars of [A-Za-z0-9-_.], got {id:?}");
    }
    Ok(())
}

/// Read, mutate, and persist a session's applets under one lock. On error,
/// nothing is written.
fn update<T>(
    session_id: &str,
    f: impl FnOnce(&mut StoredApplets) -> Result<T>,
) -> Result<(AgentApplets, T)> {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut state = load(session_id)?;
    let out = f(&mut state)?;
    save(session_id, &state)?;
    Ok((state.snapshot, out))
}

/// Mutate the store that shows instances and the store that holds the
/// requester's waits, the same store for a session's own applets, then persist
/// both. The caller holds [`LOCK`].
fn update_pair<T>(
    shown_in: &str,
    requester: Option<&str>,
    f: impl FnOnce(&mut AgentApplets, &mut BTreeMap<String, OwnerWait>) -> Result<T>,
) -> Result<(AgentApplets, T)> {
    let mut shown = load(shown_in)?;
    let out = match requester.filter(|requester| *requester != shown_in) {
        None => f(&mut shown.snapshot, &mut shown.owner_waits)?,
        Some(requester) => {
            let mut own = load(requester)?;
            let out = f(&mut shown.snapshot, &mut own.owner_waits)?;
            save(requester, &own)?;
            out
        }
    };
    save(shown_in, &shown)?;
    Ok((shown.snapshot, out))
}

fn update_home<T>(
    home: &Home<'_>,
    f: impl FnOnce(&mut AgentApplets, &mut BTreeMap<String, OwnerWait>) -> Result<T>,
) -> Result<(AgentApplets, T)> {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    update_pair(home.shown_in, Some(home.requester), f)
}

/// Like [`update_home`] for a request from the showing side, which only knows
/// the instance: its requester comes from the snapshot.
fn update_shown<T>(
    shown_in: &str,
    id: &str,
    f: impl FnOnce(&mut AgentApplets, &mut BTreeMap<String, OwnerWait>, Home<'_>) -> Result<T>,
) -> Result<(AgentApplets, T)> {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let requester = load(shown_in)?.snapshot.requesters.get(id).cloned();
    let home = Home {
        shown_in,
        requester: requester.as_deref().unwrap_or(shown_in),
    };
    update_pair(shown_in, Some(home.requester), |snapshot, waits| {
        f(snapshot, waits, home)
    })
}

fn find<'a>(state: &'a mut AgentApplets, id: &str) -> Result<&'a mut Instance> {
    state
        .get_mut(id)
        .ok_or_else(|| anyhow!("no applet instance `{id}` in this session"))
}

pub fn snapshot_for_session(session_id: &str) -> Result<AgentApplets> {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    Ok(load(session_id)?.snapshot)
}

pub fn owner_wait_for_call(session_id: &str, call_id: &str) -> Result<Option<(String, OwnerWait)>> {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    Ok(load(session_id)?
        .owner_waits
        .into_iter()
        .find(|(_, wait)| wait.call_id == call_id))
}

pub fn clear_owner_wait(session_id: &str, call_id: &str) -> Result<()> {
    update(session_id, |state| {
        state.owner_waits.retain(|_, wait| wait.call_id != call_id);
        Ok(())
    })?;
    Ok(())
}

/// Retire the abandoned turn's waits without removing its cards. A later
/// action on those cards belongs to the requester, not the interrupted call.
pub fn retire_owner_waits(session_id: &str) -> Result<()> {
    let _guard = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut state = load(session_id)?;
    if !state.owner_waits.is_empty() {
        state.owner_waits.clear();
        save(session_id, &state)?;
    }
    Ok(())
}

pub fn expire_owner_wait(session_id: &str, call_id: &str) -> Result<()> {
    update(session_id, |state| {
        if let Some(wait) = state
            .owner_waits
            .values_mut()
            .find(|wait| wait.call_id == call_id)
            && matches!(wait.outcome, OwnerWaitOutcome::Pending)
        {
            wait.outcome = OwnerWaitOutcome::Expired;
        }
        Ok(())
    })?;
    Ok(())
}

/// Insert or replace (by id, keeping position) an instance. The applet id is
/// forced to [`agent::APPLET_ID`].
pub fn mount(session_id: &str, instance: Instance) -> Result<AgentApplets> {
    mount_waiting(&Home::own(session_id), instance, None)
}

/// Mount `instance`, whose id is already the shown id, where `home` shows it.
pub fn mount_waiting(
    home: &Home<'_>,
    mut instance: Instance,
    wait: Option<OwnerWait>,
) -> Result<AgentApplets> {
    validate_id(&instance.id)?;
    instance.applet = agent::APPLET_ID.to_string();
    validate(&instance.document)?;
    Ok(update_home(home, |snapshot, waits| {
        let id = instance.id.clone();
        if snapshot.get(&id).is_some() && !home.owns(snapshot, &id) {
            bail!("applet instance `{id}` belongs to another session");
        }
        if let Some(slot) = snapshot.get_mut(&id) {
            // Revisions strictly increase so hosts can skip unchanged remounts.
            instance.document.revision = instance
                .document
                .revision
                .max(slot.document.revision + 1);
            *slot = instance;
        } else {
            if snapshot.instances.len() >= MAX_INSTANCES_PER_SESSION {
                bail!(
                    "too many applet instances in this session (max {MAX_INSTANCES_PER_SESSION}); close some first"
                );
            }
            snapshot.instances.push(instance);
        }
        if home.is_forwarded() {
            snapshot
                .requesters
                .insert(id.clone(), home.requester.to_owned());
        }
        begin_wait(waits, home, &id, wait)
    })?
    .0)
}

/// Apply patch ops. `base_revision` defaults to the current revision.
/// Returns the new snapshot and the new revision.
/// Apply patch ops to the instance shown under `id`.
pub fn patch(
    home: &Home<'_>,
    id: &str,
    base_revision: Option<u64>,
    ops: &[PatchOp],
    wait: Option<OwnerWait>,
) -> Result<(AgentApplets, u64)> {
    update_home(home, |snapshot, waits| {
        let inst = find_owned(snapshot, home, id)?;
        let base = base_revision.unwrap_or(inst.document.revision);
        let next = apply_patch(&inst.document, base, ops).map_err(|e| anyhow!("{e}"))?;
        validate(&next)?;
        let rev = next.revision;
        inst.document = next;
        begin_wait(waits, home, id, wait)?;
        Ok(rev)
    })
}

pub fn move_instance(
    home: &Home<'_>,
    id: &str,
    placement: Placement,
    wait: Option<OwnerWait>,
) -> Result<AgentApplets> {
    Ok(update_home(home, |snapshot, waits| {
        let inst = find_owned(snapshot, home, id)?;
        inst.placement = placement;
        inst.document.revision += 1;
        begin_wait(waits, home, id, wait)
    })?
    .0)
}

/// Remove the instance shown in `session_id` under `id`, from the agent or
/// from the Desktop. A pending wait on it ends as closed. Returns whether it
/// existed.
pub fn close(session_id: &str, id: &str) -> Result<(AgentApplets, bool)> {
    update_shown(session_id, id, |snapshot, waits, _| {
        Ok(close_in(snapshot, waits, id))
    })
}

/// Close an instance `home`'s requester mounted, shown under `id`.
pub fn close_home(home: &Home<'_>, id: &str) -> Result<(AgentApplets, bool)> {
    update_home(home, |snapshot, waits| {
        if snapshot.get(id).is_none() {
            return Ok(false);
        }
        find_owned(snapshot, home, id)?;
        Ok(close_in(snapshot, waits, id))
    })
}

fn close_in(
    snapshot: &mut AgentApplets,
    waits: &mut BTreeMap<String, OwnerWait>,
    id: &str,
) -> bool {
    let before = snapshot.instances.len();
    snapshot.instances.retain(|i| i.id != id);
    snapshot.requesters.remove(id);
    if let Some(wait) = waits.get_mut(id)
        && matches!(wait.outcome, OwnerWaitOutcome::Pending)
    {
        wait.outcome = OwnerWaitOutcome::Closed;
    }
    before != snapshot.instances.len()
}

/// Replace an instance's `document.state` (user input from the host). Does not
/// bump the revision, so agent patches based on it still apply.
pub fn set_state(
    session_id: &str,
    id: &str,
    value: serde_json::Value,
) -> Result<(AgentApplets, Instance)> {
    update(session_id, |state| {
        replace_state(&mut state.snapshot, id, value)
    })
}

/// Store the owner's action on the instance shown in `session_id` under `id`
/// and decide where it goes: the waiting call of the session that mounted it,
/// or a message to that session. `message` gets the instance and the id that
/// session knows it by.
pub fn record_action(
    session_id: &str,
    id: &str,
    value: serde_json::Value,
    message: impl FnOnce(&Instance, &str) -> String,
) -> Result<(AgentApplets, ActionRoute)> {
    record_checked_action(session_id, id, value, None, |inst, local| {
        Ok(message(inst, local))
    })
}

pub fn record_checked_action(
    session_id: &str,
    id: &str,
    value: serde_json::Value,
    revision: Option<u64>,
    message: impl FnOnce(&Instance, &str) -> Result<String>,
) -> Result<(AgentApplets, ActionRoute)> {
    update_shown(session_id, id, |snapshot, waits, home| {
        let local = home.local_id(id);
        if let Some(expected) = revision {
            anyhow::ensure!(
                home.requester == session_id && find(snapshot, id)?.document.revision == expected,
                "This applet changed. Review the current card."
            );
        }
        if let Some(wait) = waits.get_mut(id) {
            if wait.pending_at(chrono::Utc::now().timestamp_millis()) {
                let inst = replace_state(snapshot, id, value)?;
                wait.outcome = OwnerWaitOutcome::Answered(message(&inst, local)?);
                return Ok(ActionRoute::OwnerWait);
            }
            anyhow::ensure!(
                revision.is_none(),
                "This applet already received a response or expired."
            );
            if matches!(wait.outcome, OwnerWaitOutcome::Pending) {
                wait.outcome = OwnerWaitOutcome::Expired;
            }
            if !matches!(wait.outcome, OwnerWaitOutcome::Expired) {
                return Ok(ActionRoute::OwnerWait);
            }
        }
        Ok(ActionRoute::Notify {
            session_id: home.requester.to_owned(),
            message: message(&replace_state(snapshot, id, value)?, local)?,
        })
    })
}

/// The instance shown under `id`, if `home`'s requester mounted it.
fn find_owned<'a>(
    snapshot: &'a mut AgentApplets,
    home: &Home<'_>,
    id: &str,
) -> Result<&'a mut Instance> {
    if !home.owns(snapshot, id) {
        bail!("no applet instance `{}` in this session", home.local_id(id));
    }
    find(snapshot, id)
        .map_err(|_| anyhow!("no applet instance `{}` in this session", home.local_id(id)))
}

fn begin_wait(
    waits: &mut BTreeMap<String, OwnerWait>,
    home: &Home<'_>,
    id: &str,
    wait: Option<OwnerWait>,
) -> Result<()> {
    if let Some(mut wait) = wait {
        anyhow::ensure!(
            !waits
                .get(id)
                .is_some_and(|wait| wait.pending_at(chrono::Utc::now().timestamp_millis())),
            "applet `{}` already has a pending owner response",
            home.local_id(id)
        );
        wait.shown_in = home.is_forwarded().then(|| home.shown_in.to_owned());
        waits.insert(id.to_owned(), wait);
    }
    Ok(())
}

fn replace_state(
    snapshot: &mut AgentApplets,
    id: &str,
    value: serde_json::Value,
) -> Result<Instance> {
    let inst = find(snapshot, id)?;
    let mut doc = inst.document.clone();
    doc.state = if value.is_null() {
        serde_json::Value::Object(Default::default())
    } else {
        value
    };
    validate(&doc)?;
    inst.document = doc;
    Ok(inst.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jcode_applet_types::{Anchor, Lifetime, Scope};
    use serde_json::json;

    fn inst(id: &str, title: &str) -> Instance {
        Instance {
            id: id.into(),
            applet: "whatever".into(),
            placement: Placement::Inline {
                session_id: "s".into(),
                anchor: Anchor::End,
            },
            scope: Scope::Session {
                session_id: "s".into(),
            },
            lifetime: Lifetime::Session,
            document: serde_json::from_value(json!({
                "revision": 1, "title": title,
                "view": {"type":"text","text":"hi"}
            }))
            .unwrap(),
        }
    }

    struct Restore(Option<std::ffi::OsString>, tempfile::TempDir);

    impl Restore {
        fn new() -> Self {
            let home = Self(
                jcode_env::var_os("JCODE_HOME"),
                tempfile::tempdir().unwrap(),
            );
            crate::env::set_var("JCODE_HOME", home.1.path());
            home
        }
    }

    impl Drop for Restore {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => crate::env::set_var("JCODE_HOME", v),
                None => crate::env::remove_var("JCODE_HOME"),
            }
        }
    }

    #[test]
    fn lifecycle() {
        let _env = crate::storage::lock_test_env();
        let _home = Restore::new();
        let sid = "sess_applets_test";
        assert!(snapshot_for_session(sid).unwrap().instances.is_empty());
        mount(sid, inst("a", "A")).unwrap();
        mount(sid, inst("b", "B")).unwrap();
        let snap = mount(sid, inst("a", "A2")).unwrap();
        assert_eq!(snap.instances[0].document.title, "A2");
        assert_eq!(snap.instances[0].document.revision, 2);
        assert_eq!(snap.instances[0].applet, agent::APPLET_ID);
        assert_eq!(snap.instances[1].id, "b");

        let bad: Vec<PatchOp> =
            serde_json::from_value(json!([{"op":"replace","path":"/state","value":[1]}])).unwrap();
        assert!(patch(&Home::own(sid), "a", None, &bad, None).is_err());
        let ops: Vec<PatchOp> =
            serde_json::from_value(json!([{"op":"replace","path":"/title","value":"T"}])).unwrap();
        let (_, rev) = patch(&Home::own(sid), "a", None, &ops, None).unwrap();
        assert_eq!(rev, 3);
        assert!(patch(&Home::own(sid), "a", Some(1), &ops, None).is_err());

        let (_, i) = set_state(sid, "a", json!({"q":"x"})).unwrap();
        assert_eq!(i.document.state["q"], "x");
        assert_eq!(i.document.revision, 3, "state writes keep the revision");
        let snap = move_instance(&Home::own(sid), "a", Placement::Sidebar, None).unwrap();
        assert_eq!(snap.instances[0].document.revision, 4);
        assert!(set_state(sid, "a", json!([1])).is_err());
        assert!(mount(sid, inst("bad id!", "x")).is_err());

        let (snap, existed) = close(sid, "a").unwrap();
        assert!(existed);
        assert_eq!(snap.instances.len(), 1);
        assert_eq!(snapshot_for_session(sid).unwrap(), snap);
    }

    #[test]
    fn reply_attachments_only_commit_at_the_current_revision_and_once_per_wait() {
        let _guard = crate::storage::lock_test_env();
        let _home = Restore::new();
        let sid = "sess_action_guard";
        let wait = OwnerWait::new(
            "call".into(),
            chrono::Utc::now().timestamp_millis() + 60_000,
        );
        let mounted = mount_waiting(&Home::own(sid), inst("a", "test"), Some(wait)).unwrap();
        let valid = |rev| {
            record_checked_action(sid, "a", json!({"note":"sent"}), Some(rev), |_, _| {
                Ok("note".into())
            })
        };
        assert!(valid(2).is_err());
        assert!(
            record_checked_action(
                sid,
                "a",
                json!({"note":"wrong"}),
                Some(1),
                |_, _| anyhow::bail!("inactive action")
            )
            .is_err()
        );
        assert_eq!(snapshot_for_session(sid).unwrap(), mounted);
        assert!(matches!(valid(1), Ok((_, ActionRoute::OwnerWait))));
        assert!(valid(1).is_err());
        let (_, wait) = owner_wait_for_call(sid, "call").unwrap().unwrap();
        assert!(matches!(wait.outcome,OwnerWaitOutcome::Answered(message) if message=="note"));
    }

    #[test]
    fn a_wait_can_replace_an_expired_wait_but_not_a_live_one() {
        let _guard = crate::storage::lock_test_env();
        let _home = Restore::new();
        let session = "applet-expired-wait";
        let home = Home::own(session);
        let now = chrono::Utc::now().timestamp_millis();
        let card = inst("status", "Status");
        mount_waiting(&home, card.clone(), Some(OwnerWait::new("old".into(), now))).unwrap();
        let live = OwnerWait::new("new".into(), now + 60_000);
        mount_waiting(&home, card.clone(), Some(live.clone())).unwrap();
        assert!(owner_wait_for_call(session, "old").unwrap().is_none());
        assert!(mount_waiting(&home, card, Some(live)).is_err());
        retire_owner_waits(session).unwrap();
        let (_, route) = record_action(session, "status", serde_json::json!({}), |_, _| {
            "later click".into()
        })
        .unwrap();
        assert!(matches!(route, ActionRoute::Notify { session_id, .. } if session_id == session));
    }

    /// A worker's card is shown in the root's snapshot under a worker-tagged
    /// id, its wait stays with the worker, and actions route back to it.
    #[test]
    fn forwarded_cards_route_actions_to_their_worker() {
        let _env = crate::storage::lock_test_env();
        let dir = tempfile::tempdir().unwrap();
        let prev = jcode_env::var_os("JCODE_HOME");
        crate::env::set_var("JCODE_HOME", dir.path());
        struct Restore(Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match &self.0 {
                    Some(v) => crate::env::set_var("JCODE_HOME", v),
                    None => crate::env::remove_var("JCODE_HOME"),
                }
            }
        }
        let _home = Restore(prev);
        let (root, a, b) = ("fwd-root", "fwd-worker-a", "fwd-worker-b");
        let home_a = Home {
            shown_in: root,
            requester: a,
        };
        let home_b = Home {
            shown_in: root,
            requester: b,
        };
        let far = chrono::Utc::now().timestamp_millis() + 60_000;
        let shown_a = home_a.shown_id("status");
        let shown_b = home_b.shown_id("status");
        assert_ne!(shown_a, shown_b, "two workers' ids collide");
        assert_eq!(home_a.local_id(&shown_a), "status");
        mount_waiting(
            &home_a,
            inst(&shown_a, "A"),
            Some(OwnerWait::new("call-a".into(), far)),
        )
        .unwrap();
        let snap = mount_waiting(&home_b, inst(&shown_b, "B"), None).unwrap();
        assert_eq!(snap.instances.len(), 2);
        assert_eq!(snap.requesters.get(&shown_a).map(String::as_str), Some(a));
        assert!(snapshot_for_session(a).unwrap().instances.is_empty());
        let (_, wait) = owner_wait_for_call(a, "call-a").unwrap().unwrap();
        assert_eq!(wait.shown_in.as_deref(), Some(root));

        // The root's own agent cannot patch a worker's card.
        let ops: Vec<PatchOp> =
            serde_json::from_value(json!([{"op":"replace","path":"/title","value":"T"}])).unwrap();
        assert!(patch(&Home::own(root), &shown_a, None, &ops, None).is_err());
        assert!(patch(&home_b, &shown_a, None, &ops, None).is_err());

        assert!(
            record_checked_action(root, &shown_a, json!({}), Some(1), |_, _| Ok(
                "foreign".into()
            ))
            .is_err()
        );
        let (_, route) =
            record_action(root, &shown_a, json!({"n":1}), |_, local| local.to_owned()).unwrap();
        assert!(matches!(route, ActionRoute::OwnerWait));
        let (_, wait) = owner_wait_for_call(a, "call-a").unwrap().unwrap();
        assert!(matches!(wait.outcome, OwnerWaitOutcome::Answered(ref m) if m == "status"));
        let (_, again) =
            record_action(root, &shown_a, json!({"n":2}), |_, local| local.to_owned()).unwrap();
        assert!(
            matches!(again, ActionRoute::OwnerWait),
            "a second click is swallowed"
        );

        let (_, route) =
            record_action(root, &shown_b, json!({}), |_, local| local.to_owned()).unwrap();
        assert!(matches!(
            route,
            ActionRoute::Notify { ref session_id, ref message } if session_id == b && message == "status"
        ));

        mount_waiting(
            &home_b,
            inst(&shown_b, "B"),
            Some(OwnerWait::new("call-b".into(), far)),
        )
        .unwrap();
        let (snap, existed) = close(root, &shown_b).unwrap();
        assert!(existed);
        assert!(!snap.requesters.contains_key(&shown_b));
        let (_, wait) = owner_wait_for_call(b, "call-b").unwrap().unwrap();
        assert!(matches!(wait.outcome, OwnerWaitOutcome::Closed));
    }
}

/// Publish a session's snapshot to its connected clients.
pub fn publish(session_id: &str, snapshot: AgentApplets) {
    crate::bus::Bus::global().publish(crate::bus::BusEvent::AppletsUpdated(
        crate::bus::AppletsUpdated {
            session_id: session_id.to_string(),
            snapshot,
        },
    ));
}

fn short_hash(s: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    format!("{:04x}", h.finish() as u16)
}

/// Build the applet document an MCP resource block renders as, if any:
/// MCP-UI `ui://` HTML or URI lists, or native `application/vnd.jcode.applet+json`.
pub fn document_for_mcp_resource(
    uri: &str,
    mime_type: Option<&str>,
    text: Option<&str>,
) -> Option<Document> {
    let mime = mime_type.unwrap_or_default();
    let title = uri
        .strip_prefix("ui://")
        .unwrap_or(uri)
        .trim_end_matches('/')
        .to_string();
    let mut doc: Document = if mime == agent::JCODE_APPLET_MIME {
        serde_json::from_str(text?).ok()?
    } else if uri.starts_with("ui://") && mime.starts_with("text/uri-list") {
        let url = text?
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))?
            .to_string();
        serde_json::from_value(serde_json::json!({
            "revision": 1, "title": title,
            "view": {"type":"card","title": title,"children":[
                {"type":"text","text": url,"style":"caption","tone":"dim","max_lines":1},
                {"type":"button","label":"Open","variant":"primary",
                 "on_press":{"action":"host.open_url","args":{"url": url}}}
            ]}
        }))
        .ok()?
    } else if uri.starts_with("ui://") && (mime.starts_with("text/html") || text.is_some()) {
        serde_json::from_value(serde_json::json!({
            "revision": 1, "title": title,
            "view": {"type":"html","source": text?,"height":420}
        }))
        .ok()?
    } else {
        return None;
    };
    if doc.title.trim().is_empty() {
        doc.title = title;
    }
    Some(doc)
}

/// Mount an MCP resource as an inline applet anchored to `call_id`. Returns
/// the short replacement text for the tool output when it was mounted.
pub fn mount_mcp_resource(
    session_id: &str,
    call_id: &str,
    uri: &str,
    mime_type: Option<&str>,
    text: Option<&str>,
) -> Option<String> {
    if session_id.is_empty() {
        return None;
    }
    let document = document_for_mcp_resource(uri, mime_type, text)?;
    let id = format!("mcp-{}", short_hash(&format!("{call_id}\u{0}{uri}")));
    let instance = Instance {
        id,
        applet: agent::APPLET_ID.to_string(),
        placement: Placement::Inline {
            session_id: session_id.to_string(),
            anchor: jcode_applet_types::Anchor::ToolCall {
                call_id: call_id.to_string(),
            },
        },
        scope: jcode_applet_types::Scope::Session {
            session_id: session_id.to_string(),
        },
        lifetime: Default::default(),
        document,
    };
    match mount(session_id, instance) {
        Ok(snapshot) => {
            publish(session_id, snapshot);
            Some(format!("[Rendered UI: {uri}]"))
        }
        Err(error) => {
            crate::logging::warn(&format!("MCP UI resource {uri} not rendered: {error}"));
            None
        }
    }
}

#[cfg(test)]
mod mcp_tests {
    use super::*;

    #[test]
    fn mcp_resources_map_to_documents() {
        let html =
            document_for_mcp_resource("ui://w/chart", Some("text/html"), Some("<b>x</b>")).unwrap();
        assert_eq!(serde_json::to_value(&html.view).unwrap()["type"], "html");
        validate(&html).unwrap();
        let link = document_for_mcp_resource(
            "ui://w/link",
            Some("text/uri-list"),
            Some("# c\nhttps://example.com\n"),
        )
        .unwrap();
        validate(&link).unwrap();
        assert!(
            serde_json::to_string(&link)
                .unwrap()
                .contains("host.open_url")
        );
        let native = document_for_mcp_resource(
            "file:///x",
            Some(agent::JCODE_APPLET_MIME),
            Some(r#"{"revision":1,"title":"N","view":{"type":"text","text":"hi"}}"#),
        )
        .unwrap();
        assert_eq!(native.title, "N");
        assert!(document_for_mcp_resource("file:///x", Some("text/html"), Some("x")).is_none());
    }
}
