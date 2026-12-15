use super::*;

fn mode_agent() -> (tempfile::TempDir, Agent) {
    mode_agent_with("pinned-probe")
}

fn mode_agent_with(name: &str) -> (tempfile::TempDir, Agent) {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path().join(".jcode/skills").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: Mode test\n---\nPINNED_MODE_BODY\n"),
    )
    .unwrap();
    let agent = Agent::new_with_initial_working_dir(
        Arc::new(ArchiveReplayProvider { images: true }),
        Registry::empty(),
        project.path().to_str(),
    );
    (project, agent)
}

fn mode_announcements(messages: &[Message]) -> usize {
    messages.iter().flat_map(|m| &m.content).filter(|b| matches!(b,
        ContentBlock::Text { text, .. } if text.starts_with("<system-reminder>\n# Active Skill\n") && text.contains("PINNED_MODE_BODY")
    )).count()
}

#[test]
fn runtime_skills_list_reports_the_winning_skill_origin() {
    let home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let user_skill = home.root().join("skills/origin-probe");
    std::fs::create_dir_all(&user_skill).unwrap();
    std::fs::write(
        user_skill.join("SKILL.md"),
        "---\nname: origin-probe\ndescription: User override\nmode: true\n---\nUSER\n",
    )
    .unwrap();
    let (project, agent) = mode_agent_with("origin-probe");
    *agent.registry.skills().try_write().unwrap() = SkillRegistry::load_global().unwrap();
    let snapshot = agent.runtime_skills_snapshot();
    let rows = snapshot["skills"].as_array().unwrap();
    let find = |name| {
        rows.iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("missing skill {name}"))
    };
    let local = find("origin-probe");
    assert_eq!(local["description"], "Mode test");
    assert_eq!(local["mode"], false);
    assert_eq!(local["source"], "project");
    assert_eq!(
        local["path"],
        serde_json::json!(project.path().join(".jcode/skills/origin-probe/SKILL.md"))
    );
    let bundled = find("native-ui");
    assert_eq!(bundled["mode"], true);
    assert_eq!(bundled["source"], "bundled");
    assert_eq!(bundled["path"], "builtin:native-ui/SKILL.md");
}

#[tokio::test]
async fn pinned_mode_restores_without_duplicate_announcements_or_prompt_changes() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_project, mut agent) = mode_agent();
    let prompt = agent.build_system_prompt_split(None).static_part;
    let dynamic_prompt = agent.build_system_prompt_split(None).dynamic_part;
    assert!(agent.set_remote_active_skill(Some("pinned-probe".into())));
    let id = agent.session_id().to_owned();
    assert_eq!(
        serde_json::to_value(Session::load(&id).unwrap()).unwrap()["pinned_skill"],
        "pinned-probe"
    );
    assert_eq!(
        mode_announcements(&agent.messages_for_provider(None).await.unwrap().0),
        1
    );
    let loaded = Session::load(&id).unwrap();
    let mut attached = Agent::new_with_session(
        Arc::new(ArchiveReplayProvider { images: true }),
        Registry::empty(),
        loaded,
        None,
    );
    assert_eq!(
        attached.runtime_skills_snapshot()["active_skill"],
        "pinned-probe"
    );
    assert_eq!(
        mode_announcements(&attached.messages_for_provider(None).await.unwrap().0),
        1
    );
    agent.clear();
    assert!(agent.runtime_skills_snapshot()["active_skill"].is_null());
    agent.restore_session(&id).unwrap();
    assert_eq!(
        agent.runtime_skills_snapshot()["active_skill"],
        "pinned-probe"
    );
    assert_eq!(
        mode_announcements(&agent.messages_for_provider(None).await.unwrap().0),
        1
    );
    assert_eq!(agent.build_system_prompt_split(None).static_part, prompt);
    assert_eq!(
        agent.build_system_prompt_split(None).dynamic_part,
        dynamic_prompt
    );
    // Old clients and queued turns omit active_skill. That must not unpin a mode.
    assert!(agent.set_remote_active_skill(None));
    assert_eq!(
        agent.runtime_skills_snapshot()["active_skill"],
        "pinned-probe"
    );
    assert!(!agent.set_remote_active_skill(Some("missing-probe".into())));
    assert_eq!(
        agent.runtime_skills_snapshot()["active_skill"],
        "pinned-probe"
    );
}

#[tokio::test]
async fn pinned_mode_reappears_once_in_compacted_provider_transcript() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    for (poll_first, inherited) in [(false, false), (true, false), (false, true), (true, true)] {
        let (_project, mut parent) = mode_agent();
        assert!(parent.set_remote_active_skill(Some("pinned-probe".into())));
        let child_project = tempfile::tempdir().unwrap();
        let mut agent = if inherited {
            let mut child = Agent::new_with_initial_working_dir(
                Arc::new(ArchiveReplayProvider { images: true }),
                Registry::empty(),
                child_project.path().to_str(),
            );
            child.inherit_pinned_skill(&parent.session).unwrap();
            child
        } else {
            parent
        };
        for i in 0..80 {
            agent.add_message(
                if i % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                },
                vec![ContentBlock::Text {
                    text: format!("ordinary turn {i}"),
                    cache_control: None,
                }],
            );
        }
        let all = agent.session.messages_for_provider();
        agent
            .registry
            .compaction()
            .write()
            .await
            .hard_compact_with(&all)
            .unwrap();
        if poll_first {
            assert!(agent.poll_compaction_completion_event().is_some());
        }
        assert!(
            agent.active_skill_announcement().is_some(),
            "missing source, inherited={inherited}"
        );
        let (messages, event) = agent.messages_for_provider(None).await.unwrap();
        let durable = agent.session.messages_for_provider();
        let end = agent.registry.compaction().read().await.compacted_count();
        assert_eq!(
            mode_announcements(&messages),
            1,
            "first request after compaction, poll_first={poll_first}, inherited={inherited}, event={}, durable={}, active={}",
            event.is_some(),
            mode_announcements(&durable),
            mode_announcements(&durable[end.min(durable.len())..]),
        );
        let len = agent.session.message_count();
        assert_eq!(
            mode_announcements(&agent.messages_for_provider(None).await.unwrap().0),
            1
        );
        assert!(agent.poll_compaction_completion_event().is_none());
        assert_eq!(agent.session.message_count(), len);
    }
}

#[tokio::test]
async fn a_client_reporting_its_primary_skill_keeps_the_other_pinned_modes() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (project, mut agent) = mode_agent();
    let other = project.path().join(".jcode/skills/second-probe");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(
        other.join("SKILL.md"),
        "---\nname: second-probe\ndescription: Second mode\n---\nSECOND_BODY\n",
    )
    .unwrap();
    agent
        .set_pinned_skills(vec!["pinned-probe".into(), "second-probe".into()])
        .unwrap();
    // A client sends only the primary name with each prompt or on attach.
    assert!(agent.set_remote_active_skill(Some("pinned-probe".into())));
    assert_eq!(
        agent.session_for_split().pinned_skill_names(),
        ["pinned-probe", "second-probe"]
    );
    assert!(agent.set_queued_active_skill(Some("pinned-probe".into())));
    assert_eq!(
        agent.session_for_split().pinned_skill_names(),
        ["pinned-probe", "second-probe"]
    );
    // A skill the session does not pin still replaces the set.
    agent
        .set_pinned_skills(vec!["pinned-probe".into()])
        .unwrap();
    assert!(agent.set_remote_active_skill(Some("second-probe".into())));
    assert_eq!(
        agent.session_for_split().pinned_skill_names(),
        ["second-probe"]
    );
}

#[tokio::test]
async fn three_pinned_modes_survive_messages_reconnects_and_a_daemon_restart() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let project = tempfile::tempdir().unwrap();
    let modes = ["selfdev", "swarm", "poteto-mode"];
    for name in modes {
        let dir = project.path().join(".jcode/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {name} mode\n---\nBODY_{name}\n"),
        )
        .unwrap();
    }
    let provider = || Arc::new(ArchiveReplayProvider { images: true });
    let mut agent =
        Agent::new_with_initial_working_dir(provider(), Registry::empty(), project.path().to_str());
    agent
        .set_pinned_skills(modes.map(str::to_owned).to_vec())
        .unwrap();
    let id = agent.session_id().to_owned();
    // Every client message and queued prompt reports only its primary skill.
    for primary in ["selfdev", "poteto-mode"] {
        assert!(agent.set_remote_active_skill(Some(primary.into())));
        assert!(agent.set_queued_active_skill(Some(primary.into())));
        assert_eq!(agent.session_for_split().pinned_skill_names(), modes);
    }
    let (messages, _) = agent.messages_for_provider(None).await.unwrap();
    assert_eq!(
        messages
            .iter()
            .flat_map(|message| &message.content)
            .filter(|block| {
                matches!(block, ContentBlock::Text { text, .. } if text.contains("BODY_selfdev"))
            })
            .count(),
        1,
        "primary-skill sync repeated the complete mode set"
    );
    // A reconnect reports the primary again and a client may report none.
    assert!(agent.set_remote_active_skill(None));
    assert_eq!(agent.session_for_split().pinned_skill_names(), modes);
    // Daemon restart: a fresh instance over the same JCODE_HOME restores the
    // persisted session, then the reattached client reports its primary skill.
    let mut restarted = Agent::new_with_session(
        provider(),
        Registry::empty(),
        Session::load(&id).unwrap(),
        None,
    );
    assert_eq!(
        restarted.runtime_skills_snapshot()["pinned_skills"],
        serde_json::json!(modes)
    );
    assert!(restarted.set_remote_active_skill(Some("selfdev".into())));
    assert_eq!(restarted.session_for_split().pinned_skill_names(), modes);
    assert_eq!(
        serde_json::to_value(Session::load(&id).unwrap()).unwrap()["pinned_skills"],
        serde_json::json!(modes),
        "the pins are what reached disk, not only memory"
    );
}

#[tokio::test]
async fn changing_modes_appends_to_the_sent_prefix_even_across_restart() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_project, mut agent) = mode_agent();
    agent.set_pinned_skill(Some("pinned-probe")).unwrap();
    agent.add_message(Role::User, Message::user("first request").content);
    agent.add_message(Role::Assistant, Message::user("first reply").content);
    let (before, _) = agent.messages_for_provider(None).await.unwrap();
    assert_eq!(mode_announcements(&before), 1);

    agent.set_pinned_skill(None).unwrap();
    let (off, _) = agent.messages_for_provider(None).await.unwrap();
    assert_prefix(&before, &off);
    assert!(
        serde_json::to_string(off.last().unwrap())
            .unwrap()
            .contains("Session mode is off.")
    );

    agent.set_pinned_skill(Some("pinned-probe")).unwrap();
    let (again, _) = agent.messages_for_provider(None).await.unwrap();
    assert_prefix(&off, &again);
    assert_eq!(mode_announcements(&again), 2);
    let id = agent.session_id().to_owned();
    let mut restarted = Agent::new_with_session(
        Arc::new(ArchiveReplayProvider { images: true }),
        Registry::empty(),
        Session::load(&id).unwrap(),
        None,
    );
    let (restored, _) = restarted.messages_for_provider(None).await.unwrap();
    assert_prefix(&again, &restored);
    assert_eq!(mode_announcements(&restored), 2);
}

#[tokio::test]
async fn upgrade_keeps_the_legacy_prefix_without_reintroducing_superseded_modes() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_project, mut agent) = mode_agent();
    agent.set_pinned_skill(Some("pinned-probe")).unwrap();
    agent.add_message(Role::User, Message::user("old request").content);
    agent.set_pinned_skill(None).unwrap();
    let mut snapshot = serde_json::to_value(agent.session_for_split()).unwrap();
    snapshot
        .as_object_mut()
        .unwrap()
        .remove("legacy_mode_prefix_len");
    let mut upgraded = Agent::new_with_session(
        Arc::new(ArchiveReplayProvider { images: true }),
        Registry::empty(),
        serde_json::from_value(snapshot).unwrap(),
        None,
    );
    let (old, _) = upgraded.messages_for_provider(None).await.unwrap();
    assert_eq!(mode_announcements(&old), 0);
    assert!(
        serde_json::to_string(&old)
            .unwrap()
            .contains("Session mode is off.")
    );
    upgraded.set_pinned_skill(Some("pinned-probe")).unwrap();
    let (next, _) = upgraded.messages_for_provider(None).await.unwrap();
    assert_prefix(&old, &next);
    assert_eq!(mode_announcements(&next), 1);
}

fn assert_prefix(old: &[Message], next: &[Message]) {
    assert!(next.len() >= old.len(), "history shrank");
    assert_eq!(
        serde_json::to_vec(old).unwrap(),
        serde_json::to_vec(&next[..old.len()]).unwrap(),
        "changing modes rewrote cached history"
    );
}

#[tokio::test]
async fn saved_duplicate_modes_do_not_reach_provider_input() {
    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_project, mut agent) = mode_agent();
    agent.set_pinned_skill(Some("pinned-probe")).unwrap();
    let announcement = agent.active_skill_announcement().unwrap();
    agent.add_message(Role::User, Message::user("unrelated owner message").content);
    agent.add_message_with_display_role(
        Role::User,
        Message::user(&announcement).content,
        Some(StoredDisplayRole::System),
    );
    agent.add_message(Role::User, Message::user("next owner message").content);
    let (messages, _) = agent.messages_for_provider(None).await.unwrap();
    let serialized = serde_json::to_string(&messages).unwrap();
    assert_eq!(serialized.matches("PINNED_MODE_BODY").count(), 1);
    assert!(serialized.contains("unrelated owner message"));
    assert!(serialized.contains("next owner message"));
}

#[tokio::test]
async fn await_notices_keep_new_outputs_and_status_transitions_in_provider_input() {
    use jcode_session_types::{WakeKind, WakeKinds};

    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_project, mut agent) = mode_agent();
    let role = StoredDisplayRole::AutomaticWake(WakeKinds::from(WakeKind::AwaitResolved));
    let guidance = format!(
        "<system-reminder>\n{}\n</system-reminder>",
        crate::comm_format::AWAIT_RESOLVED_GUIDANCE,
    );
    for (status, report) in [
        ("ready", "Alpha first report"),
        ("ready", "Alpha first report"),
        ("ready", "Alpha changed report"),
        ("completed", "Alpha changed report"),
    ] {
        agent.add_message_with_display_role(
            Role::User,
            Message::user(&guidance).content,
            Some(StoredDisplayRole::System),
        );
        agent.add_message_with_display_role(
            Role::User,
            Message::user(&format!(
                "🐝 **Swarm await finished**\n\nAwait satisfied. alpha\n\nMember statuses:\n  ✓ alpha ({status})\n\nRecent outputs:\n\n--- alpha ({status}) ---\n{report}\n"
            )).content,
            Some(role),
        );
    }
    let (messages, _) = agent.messages_for_provider(None).await.unwrap();
    let wire = serde_json::to_string(&messages).unwrap();
    assert_eq!(wire.matches("Alpha first report").count(), 1);
    assert_eq!(wire.matches("Alpha changed report").count(), 1);
    assert_eq!(wire.matches("✓ ready: alpha").count(), 3);
    assert_eq!(wire.matches("✓ completed: alpha").count(), 1);
    assert_eq!(wire.matches("alpha: Same report as above.").count(), 1);
    assert_eq!(
        wire.matches(crate::comm_format::AWAIT_RESOLVED_GUIDANCE)
            .count(),
        1
    );
}

#[tokio::test]
async fn compact_await_preserves_member_states_and_first_report_delivery() {
    use jcode_session_types::{WakeKind, WakeKinds};

    let _home = crate::auth::test_sandbox::AuthTestSandbox::new().unwrap();
    let (_project, mut agent) = mode_agent();
    let messages = [
        (
            WakeKind::WorkerReported,
            "Agent alpha finished their work and is ready for more.\n\nFinal response:\nAlpha delivered evidence.\n\nIntegrate results. Continue actionable work or stop idle workers.",
        ),
        (
            WakeKind::AwaitResolved,
            "🐝 **Swarm await finished**\n\nAwait satisfied. Matched 1 member: alpha\n\nMember statuses:\n  ✓ alpha (ready)\n  ✗ beta (running)\n  ✗ gamma (running)\n\nRecent outputs:\n\n--- alpha (ready) ---\nAlpha delivered evidence.\n",
        ),
        (
            WakeKind::AwaitResolved,
            "🐝 **Swarm await finished**\n\nAwait satisfied. Matched 1 member: beta\n\nMember statuses:\n  ✗ alpha (running)\n  ✓ beta (ready)\n  ✗ gamma (running)\n\nRecent outputs:\n\n--- beta (ready) ---\nDifferent new report.\n",
        ),
    ];
    for (kind, text) in messages {
        agent.add_message_with_display_role(
            Role::User,
            Message::user(text).content,
            Some(StoredDisplayRole::AutomaticWake(WakeKinds::from(kind))),
        );
    }
    let (messages, _) = agent.messages_for_provider(None).await.unwrap();
    let wire = serde_json::to_string(&messages).unwrap();
    assert_eq!(wire.matches("Alpha delivered evidence.").count(), 1);
    assert_eq!(wire.matches("Different new report.").count(), 1);
    assert!(wire.contains("Integrate results. Continue actionable work or stop idle workers."));
    assert!(wire.contains("✗ running: beta, gamma"));
    assert!(wire.contains("✗ running: alpha, gamma"));
    assert!(wire.contains("✓ ready: alpha"));
    assert!(wire.contains("✓ ready: beta"));
}

/// The judge sees the question the user answered and the skill files the
/// agent read, so it can tell the session already follows a skill.
#[test]
fn skill_judge_digest_carries_answered_questions_and_skill_files_read() {
    struct Judge;
    #[async_trait]
    impl crate::agent::skill_advice::SkillJudge for Judge {
        async fn complete(&self, _: &str, _: &str) -> Result<String> {
            anyhow::bail!("not called")
        }
    }
    let (project, mut agent) = mode_agent_with("flow-guide");
    let skill_md = project.path().join(".jcode/skills/flow-guide/SKILL.md");
    crate::agent::skill_advice::install_test_judge(agent.session.id(), Arc::new(Judge));
    agent.session.replace_messages(
        serde_json::from_value(serde_json::json!([
            {"id": "u1", "role": "user", "content": [{"type": "text", "text": "Plan the release"}]},
            {"id": "a1", "role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "ask", "input": {}}]},
            {"id": "r1", "role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "User answers"}],
             "ask": {"questions": [{"question": "Which workflow?",
                                    "options": [{"label": "Flow guide"}, {"label": "Freeform"}]}],
                     "response": {"answers": [{"selected": ["Flow guide"]}]}}},
            {"id": "a2", "role": "assistant", "content": [
                {"type": "tool_use", "id": "t2", "name": "read", "input": {"file_path": skill_md}},
                {"type": "text", "text": "Following the flow guide."}]}
        ]))
        .unwrap(),
    );
    let config = crate::config::SkillSuggestionsConfig {
        every_turns: 1,
        ..Default::default()
    };
    let (request, _) = agent
        .plan_skill_judge(&config)
        .unwrap()
        .expect("the judge is due");
    let prompt = request.user_prompt();
    assert!(
        prompt.contains("Asked: Q: Which workflow? → Flow guide"),
        "{prompt}"
    );
    assert!(
        prompt.contains("Skill files read: flow-guide/SKILL.md"),
        "{prompt}"
    );
    assert!(prompt.contains("Tools: ask, read"), "{prompt}");
}
