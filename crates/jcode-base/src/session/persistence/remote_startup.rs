use super::*;

impl Session {
    pub fn load_for_remote_startup(session_id: &str) -> Result<Self> {
        Self::read_remote_startup(session_id, &mut PreviewTracker::default())
            .map(|(session, _)| session)
    }

    /// Attachment selectors need message metadata, without hydrating image bodies.
    pub fn load_for_image_catalog(session_id: &str) -> Result<Self> {
        Self::load_remote_snapshot(session_id, false, &mut PreviewTracker::default())
            .map(|(session, _)| session)
    }

    pub(in crate::session) fn read_remote_startup(
        session_id: &str,
        preview: &mut PreviewTracker,
    ) -> Result<(Self, usize)> {
        Self::load_remote_snapshot(session_id, true, preview)
    }

    fn load_remote_snapshot(
        session_id: &str,
        hydrate_images: bool,
        preview: &mut PreviewTracker,
    ) -> Result<(Self, usize)> {
        let path = session_path(session_id)?;
        let load_start = Instant::now();
        let snapshot_bytes = file_len_or_zero(&path);
        let snapshot_start = Instant::now();
        let snapshot = if let Some((mut snapshot, messages)) =
            super::super::snapshot_reader::load_with::<RemoteStartupSessionSnapshot>(
                &path,
                snapshot_bytes,
                |messages| preview.observe(messages),
            ) {
            snapshot.messages = messages;
            snapshot
        } else {
            *preview = PreviewTracker::default();
            serde_json::from_slice(&std::fs::read(&path)?)?
        };
        let snapshot_ms = snapshot_start.elapsed().as_millis();
        let mut session = Self::session_from_remote_startup_snapshot(snapshot);
        let (mut dedupe, snapshot_duplicates) = JournalReplayDedupe::start(&mut session);
        session.refresh_agent_model_overrides()?;
        let journal_path = session_journal_path_from_snapshot(&path);
        let journal_bytes = file_len_or_zero(&journal_path);
        let journal_start = Instant::now();
        let mut journal_entries = 0usize;
        replay_journal_lines(&journal_path, |entry| {
            journal_entries += 1;
            let Some(entry) = dedupe.filter(entry) else {
                return;
            };
            session.apply_journal_meta(entry.meta);
            session.messages.extend(entry.append_messages);
            session.replay_events.extend(entry.append_replay_events);
        })?;
        let journal_ms = journal_start.elapsed().as_millis();
        let finalize_start = Instant::now();
        session.refresh_agent_model_overrides()?;
        session.backfill_prompt_title();
        session.reset_persist_state(path.exists());
        session.reset_provider_messages_cache();
        session.mark_memory_profile_dirty();
        if hydrate_images {
            crate::session::images::image_blobs::hydrate(&session.id, &mut session.messages);
            session.migrate_image_markers();
        }
        let finalize_ms = finalize_start.elapsed().as_millis();
        crate::logging::info(&format!(
            "[TIMING] remote_startup_load: session={}, snapshot={}ms, journal={}ms, finalize={}ms, snapshot_bytes={}, journal_bytes={}, journal_entries={}, messages={}, total={}ms",
            session.id,
            snapshot_ms,
            journal_ms,
            finalize_ms,
            snapshot_bytes,
            journal_bytes,
            journal_entries,
            session.messages.len(),
            load_start.elapsed().as_millis(),
        ));
        crate::logging::event_info(
            "SESSION_PERSISTENCE",
            vec![
                ("phase", "remote_startup_load_done".to_string()),
                ("session_id", session.id.clone()),
                ("path", path.display().to_string()),
                ("status", format!("{:?}", session.status)),
                ("messages", session.messages.len().to_string()),
                ("snapshot_bytes", snapshot_bytes.to_string()),
                ("journal_bytes", journal_bytes.to_string()),
                ("journal_entries", journal_entries.to_string()),
                ("snapshot_ms", snapshot_ms.to_string()),
                ("journal_ms", journal_ms.to_string()),
                ("finalize_ms", finalize_ms.to_string()),
                ("elapsed_ms", load_start.elapsed().as_millis().to_string()),
            ],
        );
        Ok((session, snapshot_duplicates))
    }
}
