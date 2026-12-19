use super::*;

impl Agent {
    /// Cache-retention provider. Refine generic OpenAI only with a pinned credential mode.
    pub(super) fn kv_cache_provider_identity(&self) -> String {
        let name = self.provider.name().to_string();
        if !name.eq_ignore_ascii_case("openai") {
            return name;
        }
        match self.provider.active_explicit_credential() {
            Some(jcode_provider_core::ResolvedCredential::ApiKey) => "openai-api".into(),
            Some(jcode_provider_core::ResolvedCredential::Oauth) => "openai-oauth".into(),
            None => name,
        }
    }

    /// Prompt caches are per OAuth account; attribute failover to the account, not an eviction.
    pub(super) fn kv_cache_account_identity(&self) -> Option<String> {
        if self.provider.active_resolved_credential()
            != Some(jcode_provider_core::ResolvedCredential::Oauth)
        {
            return None;
        }
        // An unbound runtime authenticates with the globally active account.
        self.provider.oauth_account_label().or_else(|| {
            match jcode_provider_core::parse_provider_hint(self.provider.name()) {
                Some(jcode_provider_core::ActiveProvider::Claude) => {
                    crate::auth::claude::active_account_label()
                }
                Some(jcode_provider_core::ActiveProvider::OpenAI) => {
                    crate::auth::codex::active_account_label()
                }
                _ => None,
            }
        })
    }

    #[cfg(test)]
    pub(super) fn begin_kv_cache_monitor_request(&mut self, event: &ServerEvent, model: &str) {
        self.begin_kv_cache_monitor_request_for(event, model, &[]);
    }

    /// Begin cache telemetry for a request whose exact provider messages are
    /// known. A provider that appends an effort update reports it here; the
    /// classifier never infers one from the stored transcript.
    pub(super) fn begin_kv_cache_monitor_request_for(
        &mut self,
        event: &ServerEvent,
        model: &str,
        messages: &[Message],
    ) {
        let ServerEvent::KvCacheRequest {
            system_static_hash,
            tools_hash,
            messages_hash,
            message_hashes,
            message_count,
            tool_count,
            ..
        } = event
        else {
            return;
        };
        let effort_plan = self.provider.responses_effort_wire_plan(messages);
        let provider = self.kv_cache_provider_identity();
        let route = crate::kv_cache_monitor::RequestRoute {
            // Codex OAuth publishes no retention. The cold-cache estimate lets
            // a long idle gap explain its miss instead of reading as unknown.
            cache_ttl_secs: crate::provider::cache_ttl_for_provider_model(&provider, Some(model))
                .or_else(|| {
                    crate::provider::shake_cache_ttl_for_provider_model(&provider, Some(model))
                }),
            ttl_is_estimate: crate::provider::cache_ttl_is_estimate(&provider),
            provider,
            model: model.to_string(),
            upstream_provider: self.last_upstream_provider.clone(),
            account: self.kv_cache_account_identity(),
            reasoning_effort: effort_plan.top_level,
            appended_effort_update: effort_plan.appended_update.map(|update| {
                jcode_base::kv_cache_monitor::EffortUpdate {
                    from: update.from.unwrap_or_else(|| "default".to_owned()),
                    to: update.to,
                }
            }),
        };
        let signature = crate::kv_cache_monitor::RequestSignature {
            system_static_hash: *system_static_hash,
            tools_hash: *tools_hash,
            tool_count: *tool_count,
            messages_hash: *messages_hash,
            message_hashes: message_hashes.clone(),
            message_count: *message_count,
        };
        self.kv_cache_monitor.begin_request(route, signature);
    }

    /// Classify the completed request's usage. Returns the event to send when
    /// the request missed the KV cache.
    #[cfg(test)]
    pub(super) fn finish_kv_cache_monitor_request(
        &mut self,
        input: u64,
        cache_read: Option<u64>,
        cache_creation: Option<u64>,
    ) -> Option<ServerEvent> {
        let reusable = crate::compaction::reusable_cache_tokens_from_usage(
            self.provider.name(),
            input,
            cache_read,
            cache_creation,
        );
        let prefix = crate::compaction::effective_context_tokens_from_usage(
            self.provider.name(),
            input,
            cache_read,
            cache_creation,
        );
        self.finish_kv_cache_monitor_request_with_reconnect(
            reusable,
            Some(prefix),
            cache_read,
            false,
        )
    }

    pub(super) fn finish_kv_cache_monitor_request_with_reconnect(
        &mut self,
        reusable: u64,
        prefix: Option<u64>,
        cache_read: Option<u64>,
        reconnected: bool,
    ) -> Option<ServerEvent> {
        let miss = self
            .kv_cache_monitor
            .finish_request_with_prefix(reusable, prefix, cache_read);
        if !self.session.is_ephemeral()
            && reusable > 0
            && let Err(error) = self.kv_cache_monitor.save_checkpoint(self.session.id())
        {
            logging::warn(&format!(
                "Failed to save KV cache baseline for {}: {error}",
                self.session.id()
            ));
        }
        let miss = miss?;
        let reconnected = reconnected
            && miss.documented_cause.is_none()
            && matches!(
                miss.reason,
                crate::kv_cache_monitor::MissReason::LowRead
                    | crate::kv_cache_monitor::MissReason::ZeroRead
            );
        let expected_refresh = miss.reason.is_expected_rewrite();
        let label = if expected_refresh {
            "KV_CACHE_REFRESH"
        } else {
            "KV_CACHE_MISS"
        };
        let diagnostic = format!(
            "{label} session={} reason={} harness_caused={} missed={} expected={} read={} documented={:?}{} detail={:?}",
            self.session.id(),
            miss.reason.id(),
            miss.reason.harness_caused(),
            miss.missed_tokens,
            miss.expected_tokens,
            miss.read_tokens,
            miss.documented_cause,
            if reconnected {
                " reconnect_before_request=true"
            } else {
                ""
            },
            miss.detail,
        );
        if expected_refresh {
            logging::info(&diagnostic);
        } else {
            logging::warn(&diagnostic);
        }
        Some(ServerEvent::KvCacheMiss {
            reason: if reconnected {
                "after_websocket_reconnect".into()
            } else {
                miss.reason.id().to_string()
            },
            harness_caused: miss.reason.harness_caused(),
            missed_tokens: miss.missed_tokens,
            expected_tokens: miss.expected_tokens,
            read_tokens: miss.read_tokens,
            message: if reconnected {
                format!("{} [after WebSocket reconnect]", miss.message())
            } else {
                miss.message()
            },
            documented_cause: miss.documented_cause,
        })
    }
}
