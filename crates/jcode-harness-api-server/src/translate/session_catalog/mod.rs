use super::*;

mod activity;

impl PersistedSessionMetadata {
    fn swarm_parent(&self, session_id: &str) -> Option<&str> {
        self.parent_id.as_deref().filter(|parent| {
            (self.is_swarm_worker || self.is_debug)
                && !self.hidden
                && !parent.trim().is_empty()
                && *parent != session_id
        })
    }
}

struct CatalogPolicy {
    hidden: BTreeSet<String>,
    include_archived: bool,
    now: u64,
}

impl BridgeState {
    pub(super) fn list_sessions(&mut self, api_id: u64, request: &Value) -> Vec<Outbound> {
        if request["req"] == "resolve_sessions" {
            return self.resolve_sessions(api_id, request);
        }
        let list_started = std::time::Instant::now();
        // A fresh API connection has not received a daemon `state`
        // snapshot. Start with every persisted record, then merge the
        // live snapshot so unattached dashboards and global event
        // subscribers discover complete session state.
        let limit = request["limit"].as_u64().map(|limit| limit as usize);
        let include_archived = request["include_archived"].as_bool().unwrap_or(false);
        let hidden = Self::hidden_side_question_ids();
        let scan_limit = limit.map(|limit| limit.saturating_add(hidden.len()));
        let mut ids: BTreeSet<String> = Self::stored_session_ids(scan_limit).into_iter().collect();
        ids.extend(self.known_sessions.iter().cloned());
        if let Some(attached) = self.session_id.clone() {
            ids.insert(attached);
        }
        ids.retain(|id| !hidden.contains(id));
        if let Some(limit) = limit {
            let saved = Self::saved_session_ids();
            ids.extend(saved.iter().filter(|id| !hidden.contains(*id)).cloned());
            if ids.len() > limit {
                if !include_archived && !saved.is_empty() {
                    let archive = Self::load_archive_state();
                    ids.retain(|id| !archive.sessions.contains_key(id));
                }
                let mut recent: Vec<_> = ids.into_iter().collect();
                recent.sort_by_cached_key(|id| {
                    std::cmp::Reverse((saved.contains(id), Self::session_modified_ms(id)))
                });
                ids = recent.into_iter().take(limit).collect();
            }
        }
        let ids_loaded = list_started.elapsed();
        // Connected user clients must remain discoverable even when
        // their idle session is older than the persisted recency page.
        ids.extend(self.user_connected_sessions.iter().cloned());
        let mut indexed_metadata = Self::indexed_session_metadata();
        let write_guard = Self::state_write_guard();
        let mut archive = Self::load_archive_state();
        let write_guard = archive.archive_after_days.map(|_| write_guard);
        let policy = CatalogPolicy {
            hidden,
            include_archived,
            now: Self::now_ms(),
        };
        let before_retention = archive.sessions.len();
        let mut seen = ids.clone();
        let mut sessions = Vec::new();
        while !ids.is_empty() {
            let mut batch =
                self.session_catalog_rows(ids, &mut indexed_metadata, &mut archive, &policy);
            // Only visible rows can pull in their owners. Seen ids include
            // filtered rows, so an archived parent or a cycle ends traversal.
            ids = batch
                .iter()
                .filter_map(|row| row.parent_session_id.as_ref())
                .filter(|id| seen.insert((*id).clone()))
                .filter(|id| {
                    !policy.hidden.contains(*id)
                        && Self::resolve_session_metadata(id).is_some_and(|record| !record.hidden)
                })
                .cloned()
                .collect();
            sessions.append(&mut batch);
        }
        if archive.sessions.len() != before_retention
            && let Err(message) = Self::save_archive_state(&archive)
        {
            return Self::error_reply(api_id, ErrorCode::Internal, &message);
        }
        drop(write_guard);
        let metadata_loaded = list_started.elapsed();
        jcode_harness_api::enrich_sessions_from_local_edit_stats(&mut sessions);
        let workers = jcode_harness_api::local_worker_meta(&sessions);
        let completed = list_started.elapsed();
        diag!(
            "harness API bridge: list_sessions ids={:.1}ms metadata={:.1}ms total={:.1}ms count={}",
            ids_loaded.as_secs_f64() * 1_000.0,
            metadata_loaded.as_secs_f64() * 1_000.0,
            completed.as_secs_f64() * 1_000.0,
            sessions.len()
        );
        vec![Outbound::Reply(ServerFrame::reply(
            api_id,
            ApiEvent::Sessions { sessions, workers },
        ))]
    }

    fn resolve_sessions(&mut self, api_id: u64, request: &Value) -> Vec<Outbound> {
        let invalid = || {
            Self::error_reply(
                api_id,
                ErrorCode::InvalidRequest,
                "Expected at most 256 native session IDs",
            )
        };
        let Some(values) = request["session_ids"].as_array().filter(|v| v.len() <= 256) else {
            return invalid();
        };
        let mut ids = BTreeSet::new();
        for value in values {
            let Some(id) = value
                .as_str()
                .filter(|id| jcode_todo_policy::store::is_safe_session_id(id))
            else {
                return invalid();
            };
            ids.insert(id.to_owned());
        }
        let policy = CatalogPolicy {
            hidden: Self::hidden_side_question_ids(),
            include_archived: false,
            now: Self::now_ms(),
        };
        let mut archive = Self::load_archive_state();
        ids.retain(|id| {
            !policy.hidden.contains(id)
                && !archive.sessions.contains_key(id)
                && Self::session_record_path(id)
                    .is_some_and(|path| path.symlink_metadata().is_ok_and(|m| m.is_file()))
                && Self::resolve_session_metadata(id).is_some_and(|m| !m.hidden)
        });
        let sessions = self.session_catalog_rows(
            ids,
            &mut Self::indexed_session_metadata(),
            &mut archive,
            &policy,
        );
        let workers = jcode_harness_api::local_worker_meta(&sessions);
        vec![Outbound::Reply(ServerFrame::reply(
            api_id,
            ApiEvent::Sessions { sessions, workers },
        ))]
    }

    fn session_catalog_rows(
        &mut self,
        mut ids: BTreeSet<String>,
        indexed_metadata: &mut BTreeMap<String, RecentSessionIndexEntry>,
        archive: &mut ArchiveState,
        policy: &CatalogPolicy,
    ) -> Vec<SessionInfo> {
        ids.retain(|id| !policy.hidden.contains(id));
        if let Some(days) = archive.archive_after_days {
            let cutoff = policy.now.saturating_sub(u64::from(days) * 86_400_000);
            for id in &ids {
                if self.session_id.as_ref() != Some(id)
                    && !self.user_connected_sessions.contains(id)
                    && !archive.sessions.contains_key(id)
                    && Self::session_modified_ms(id).is_some_and(|modified| modified < cutoff)
                {
                    archive.sessions.insert(id.clone(), policy.now);
                }
            }
        }
        ids.retain(|id| policy.include_archived || !archive.sessions.contains_key(id));
        let legacy_activity = Self::backfill_session_activity(&ids, indexed_metadata);
        let mut metadata: BTreeMap<String, PersistedSessionMetadata> = ids
            .iter()
            .filter_map(|id| {
                indexed_metadata
                    .get(id)
                    .map(|entry| {
                        let mut metadata = PersistedSessionMetadata::from(entry);
                        // Rows indexed before labels were tracked have
                        // no label. Only saved sessions can carry one,
                        // so the record read stays rare.
                        if metadata.saved && metadata.save_label.is_none() {
                            metadata.save_label = Self::resolve_session_metadata(id)
                                .and_then(|record| record.save_label);
                        }
                        metadata
                    })
                    .or_else(|| Self::resolve_session_metadata(id))
                    .map(|metadata| (id.clone(), metadata))
            })
            .collect();
        Self::backfill_prompt_titles(&ids, indexed_metadata, &mut metadata);
        for id in &ids {
            if !self.session_dirs.contains_key(id)
                && let Some(dir) = metadata
                    .get(id)
                    .and_then(|metadata| metadata.working_dir.clone())
            {
                self.session_dirs.insert(id.clone(), dir);
            }
        }
        let mut rows: Vec<_> = ids
            .into_iter()
            .map(|session_id| SessionInfo {
                user_connected: self.user_connected_sessions.contains(&session_id),
                edit_stats: None,
                context: activity::context_for_session(
                    &session_id,
                    indexed_metadata,
                    &legacy_activity,
                ),
                parent_session_id: None,
                agent_label: None,
                spawn_grant: metadata
                    .get(&session_id)
                    .and_then(|record| record.spawn_grant.clone()),
                swarm_status: None,
                working_dir: self
                    .session_dirs
                    .get(&session_id)
                    .or_else(|| self.user_connected_session_dirs.get(&session_id))
                    .cloned(),
                title: metadata
                    .get(&session_id)
                    .and_then(PersistedSessionMetadata::display_title),
                status: if self.session_id.as_ref() == Some(&session_id) {
                    "attached".into()
                } else {
                    "idle".into()
                },
                transcript_bytes: Self::transcript_bytes(&session_id),
                saved: metadata.get(&session_id).is_some_and(|value| value.saved),
                save_label: metadata
                    .get(&session_id)
                    .and_then(PersistedSessionMetadata::save_label),
                updated_at_ms: metadata
                    .get(&session_id)
                    .and_then(|value| value.updated_at_ms)
                    .or_else(|| Self::session_modified_ms(&session_id).map(|value| value as i64)),
                last_active_at_ms: metadata
                    .get(&session_id)
                    .and_then(|value| value.last_active_at_ms),
                archived: archive.sessions.contains_key(&session_id),
                archived_at_ms: archive.sessions.get(&session_id).copied(),
                session_id,
            })
            .collect();
        jcode_harness_api::enrich_sessions_from_local_swarm_state(&mut rows);
        for row in &mut rows {
            if row.parent_session_id.is_none() {
                let record = if indexed_metadata.contains_key(&row.session_id) {
                    Self::resolve_session_metadata(&row.session_id)
                } else {
                    metadata.remove(&row.session_id)
                };
                if let Some(record) = record {
                    Self::fill_transcript_swarm_parent(row, record);
                }
            }
        }
        rows
    }

    fn fill_transcript_swarm_parent(session: &mut SessionInfo, record: PersistedSessionMetadata) {
        session.parent_session_id = record.swarm_parent(&session.session_id).map(str::to_owned);
        if session.spawn_grant.is_none() {
            session.spawn_grant = record.spawn_grant;
        }
        if session.parent_session_id.is_some() {
            session
                .context
                .get_or_insert_with(Default::default)
                .activity
                .get_or_insert(jcode_harness_api::SessionCatalogActivity {
                    origin: jcode_harness_api::SessionOrigin::Agent,
                    last_agent_activity_at_ms: None,
                    last_message_at_ms: None,
                })
                .origin = jcode_harness_api::SessionOrigin::Agent;
        }
    }
}
