use super::*;
use anyhow::Result;
use jcode_session_types::{
    SpawnGrant, SpawnLimits, SpawnModelPolicy, SpawnRights, WorkerIsolation,
};

#[test]
fn spawn_grant_survives_snapshot_journal_and_startup_restore() -> Result<()> {
    let _lock = lock_env();
    let home = tempfile::tempdir()?;
    let _home = EnvVarGuard::set("JCODE_HOME", home.path().as_os_str());
    let id = "session_spawn_grant_restore";
    let mut session = Session::create_with_id(id.into(), None, Some("grant test".into()));
    session.mark_swarm_worker();
    let grant = SpawnGrant {
        modes: vec!["swarm".into()],
        profile: Some("orchestrator".into()),
        tools: Some(vec!["swarm".into(), "read".into()]),
        exclude_tools: vec!["bash".into()],
        spawn: Some(SpawnRights {
            depth: 1,
            max_agents: 2,
            profiles: vec!["task".into()],
            models: vec!["provider:model".into()],
        }),
        limits: SpawnLimits {
            requests: Some(40),
            ..SpawnLimits::default()
        },
        budget_only: false,
        model_policy: SpawnModelPolicy {
            route_allowlists: vec![vec!["provider:model".into()]],
            effort_cap: Some("low".into()),
        },
    };
    session.spawn_grant = Some(grant.clone());
    session.worker_isolation = WorkerIsolation::ReadOnly;
    session.add_message(
        Role::User,
        vec![ContentBlock::Text {
            text: "x".repeat(2 * 1024 * 1024),
            cache_control: None,
        }],
    );
    session.save()?;

    let assert_restore = |expected: &SpawnGrant| -> Result<()> {
        for restored in [
            Session::load(id)?,
            Session::load_startup_stub(id)?,
            Session::load_for_remote_startup(id)?,
        ] {
            assert!(restored.is_swarm_worker());
            assert_eq!(restored.spawn_grant(), Some(expected));
            assert_eq!(restored.worker_isolation(), WorkerIsolation::ReadOnly);
        }
        Ok(())
    };
    assert_restore(&grant)?;
    let narrower = SpawnGrant {
        tools: Some(vec![]),
        spawn: None,
        ..grant
    };
    session.spawn_grant = Some(narrower.clone());
    session.save()?;
    assert!(session_journal_path(id)?.exists());
    assert_restore(&narrower)
}
