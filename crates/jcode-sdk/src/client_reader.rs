use super::*;

/// The session an event belongs to, when it names one.
pub(super) fn event_session(event: &ApiEvent) -> Option<&str> {
    use ApiEvent::*;
    match event {
        TextDelta { session_id, .. }
        | TextDone { session_id, .. }
        | TextReplace { session_id, .. }
        | ReasoningDelta { session_id, .. }
        | McpReady { session_id, .. }
        | ReasoningDone { session_id, .. }
        | ToolStart { session_id, .. }
        | ToolInputDelta { session_id, .. }
        | ToolExec { session_id, .. }
        | ToolOutputDelta { session_id, .. }
        | ToolDone { session_id, .. }
        | ToolCall { session_id, .. }
        | Tools { session_id, .. }
        | SidePanelState { session_id, .. }
        | TokenUsage { session_id, .. }
        | RequestUsage { session_id, .. }
        | ContextCapChanged { session_id, .. }
        | CompactionThresholdChanged { session_id, .. }
        | ContextOccupancy { session_id, .. }
        | CacheKeepalive { session_id, .. }
        | KvCacheMiss { session_id, .. }
        | MemoryInjected { session_id, .. }
        | MemoryActivity { session_id, .. }
        | TurnDone { session_id, .. }
        | SoftInterruptInjected { session_id, .. }
        | TurnStopped { session_id, .. }
        | BackgroundProgress { session_id, .. }
        | BackgroundTasks { session_id, .. }
        | PeerUserMessage { session_id, .. }
        | MobileSessionCloseRequested { session_id, .. }
        | AgentMessage { session_id, .. }
        | SwarmWorkerNotice { session_id, .. }
        | MessageAccepted { session_id, .. }
        | AskRequest { session_id, .. }
        | PermissionRequest { session_id, .. }
        | SessionStatus { session_id, .. }
        | SwarmStatus { session_id, .. }
        | SessionRecovery { session_id, .. }
        | ModelInfo { session_id, .. }
        | ModelSwitch { session_id, .. }
        | RuntimeInfo { session_id, .. }
        | SpeedModeChanged { session_id, .. }
        | SpeedModeReported { session_id, .. }
        | ProviderStatusDetail { session_id, .. }
        | PersistentTurn { session_id, .. }
        | ConnectionPhase { session_id, .. }
        | Models { session_id, .. }
        | Compacted { session_id, .. }
        | SessionRenamed { session_id, .. }
        | ProjectMcp { session_id, .. }
        | RuntimeCommandResult { session_id, .. }
        | SessionClosed { session_id, .. }
        | HistoryPage { session_id, .. }
        | PromptPreviews { session_id, .. }
        | HistoryImageChunk { session_id, .. }
        | SessionImages { session_id, .. }
        | SessionImage { session_id, .. }
        | ShakeTools { session_id, .. }
        | CompactedHistory { session_id, .. }
        | QueuedPrompts { session_id, .. }
        | RolloutAdmission { session_id, .. }
        | QueuedPromptRemoved { session_id, .. }
        | QueuedPromptEdited { session_id, .. }
        | ToolReceipts { session_id, .. }
        | ToolTokenUsage { session_id, .. }
        | SidePaneImages { session_id, .. }
        | AppletState { session_id, .. }
        | RoutingDecision { session_id, .. }
        | RoutingGate { session_id, .. }
        | RoutingGateClosed { session_id, .. }
        | ProviderGuardrailRetry { session_id, .. }
        | WakeRequested { session_id, .. }
        | FocusRequested { session_id, .. }
        | SkillAdvice { session_id, .. }
        | CompactionDivider { session_id, .. }
        | AgentMessageSent { session_id, .. }
        | UserImageIds { session_id, .. }
        | ClientAskState { session_id, .. }
        | ClientAsks { session_id, .. }
        | ClientAskResolved { session_id, .. }
        | AskSettled { session_id, .. }
        | AskClosed { session_id, .. }
        | UsageLimit { session_id, .. }
        | FileReferences { session_id, .. }
        | FileReferenceOpened { session_id, .. }
        | SessionGitHead { session_id, .. }
        | SessionGit { session_id, .. }
        | FileContent { session_id, .. }
        | DirectoryEntries { session_id, .. }
        | Files { session_id, .. }
        | TextMatches { session_id, .. }
        | FileStatus { session_id, .. }
        | TodoState { session_id, .. }
        | History { session_id, .. } => Some(session_id.as_str()),
        Attached { session, .. } => Some(session.session_id.as_str()),
        _ => None,
    }
}

/// The reader thread: correlates replies, fans stream events out.
pub(super) fn spawn_reader(inner: Arc<Inner>, mut reader: Box<dyn BufRead + Send>) {
    std::thread::spawn(move || {
        let mut order = 0u64;
        loop {
            // The first reply only carries handshake data. Do not accept the
            // much larger history allowance before negotiating the protocol.
            let next = if order == 0 {
                read_frame::<_, ServerFrame>(&mut std::io::Read::take(&mut reader, 1024 * 1024))
            } else {
                read_frame(&mut reader)
            };
            let frame = match next {
                Ok(frame) => frame,
                Err(error) => {
                    if let Ok(mut reason) = inner.disconnect_reason.lock() {
                        *reason = Some(error.into());
                    }
                    break;
                }
            };
            // Unknown kinds are skipped silently, per the protocol's
            // forward-compatibility rule.
            if matches!(frame.event, ApiEvent::Unknown) {
                continue;
            }
            order += 1;
            if let Some(reply_to) = frame.reply_to {
                let waiter = inner
                    .pending
                    .lock()
                    .ok()
                    .and_then(|mut pending| pending.remove(&reply_to));
                if let Some(waiter) = waiter {
                    let _ = waiter.send((frame, order));
                    continue;
                }
                if reply_to.is_multiple_of(2)
                    || matches!(frame.event, ApiEvent::RuntimeCommandResult { .. })
                {
                    continue;
                }
            }
            // Late private replies must never reach session or global subscribers.
            if matches!(
                frame.event,
                ApiEvent::ProjectMcp { .. }
                    | ApiEvent::SessionGit { .. }
                    | ApiEvent::SessionGitHead { .. }
                    | ApiEvent::TranscriptStream(_)
                    | ApiEvent::AudioTranscript { .. }
            ) {
                continue;
            }
            // Not a reply anyone is waiting on: a stream event. Dead
            // subscriptions are dropped here as well as in `EventStream::drop`,
            // so a leaked stream cannot grow the fan-out list forever.
            if let Ok(mut subs) = inner.subscribers.lock() {
                let session = event_session(&frame.event);
                subs.retain(|sub| {
                    if let (Some(request), Some(reply)) = (sub.request, frame.reply_to)
                        && request != reply
                    {
                        return true;
                    }
                    match (&sub.session, session) {
                        // A filtered subscription only wants its own session's
                        // events. Events that name *no* session still go to it:
                        // `error` is the one that matters, since the harness
                        // sends it instead of `turn_done`, and dropping it
                        // leaves a turn waiting forever for an end that will
                        // never come.
                        (Some(want), Some(got)) if want != got => true,
                        _ => sub.sink.send((order, frame.event.clone())).is_ok(),
                    }
                });
            }
        }
        if let Some(shutdown) = &inner.shutdown {
            shutdown();
        }
        inner.closed.store(true, Ordering::Relaxed);
        // Fail everything in flight rather than leaving callers blocked on a
        // reply that can never arrive.
        if let Ok(mut pending) = inner.pending.lock() {
            pending.clear();
        }
        if let Ok(mut subs) = inner.subscribers.lock() {
            subs.clear();
        }
    });
}
