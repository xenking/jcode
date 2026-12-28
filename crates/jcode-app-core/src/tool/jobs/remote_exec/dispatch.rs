use super::*;

pub(super) fn native(session: &str) -> bool {
    policy::scoped(session)
        && !session.starts_with(SWARM_CHILD_PREFIX)
        && !sandbox::managed(session)
}

/// A native worker's stream, cwd and selected name must be from one snapshot.
/// The generic command pool is updated separately and is not authoritative
/// during a reconnect. Hold the selection and registration through enqueue.
fn with_native_client<T>(
    session: &str,
    owner: Option<&std::sync::Weak<sandbox::Permit>>,
    use_client: impl FnOnce(&Arc<Client>, &EnvSlot, &SessionEnvs) -> Option<T>,
) -> Result<T> {
    let envs = SESSION_ENVS.lock().unwrap_or_else(|e| e.into_inner());
    let entry = envs.get(session);
    if let Some(owner) = owner {
        anyhow::ensure!(
            entry.is_some_and(|e| e.sandbox_turn.ptr_eq(owner)),
            "The execution turn changed. The tool was not run."
        );
    }
    let workers = SESSION_WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    entry
        .and_then(|entry| {
            let name = entry.active.as_deref()?;
            let slot = entry.envs.get(name)?;
            if name == sandbox::SLOT {
                entry.sandbox_turn.upgrade()?;
            } else if !slot.config.command.is_empty() || workers.get(session)? != &slot.config {
                return None;
            }
            let client = slot.client.as_ref().filter(|c| c.online())?;
            use_client(client, slot, entry)
        })
        .ok_or_else(|| sandbox::not_run(session, entry))
}

pub(super) fn native_client(session: &str) -> Result<(Arc<Client>, Option<PathBuf>)> {
    with_native_client(session, None, |client, slot, _| {
        Some((client.clone(), slot.config.working_dir.clone()))
    })
}

/// A legacy receipt belongs to the original native socket, not its name or
/// a replacement at the same path. Check selection and enqueue atomically.
pub(super) fn submit_receipt_read(
    session: &str,
    original: &Arc<Client>,
    path: &str,
    limit: usize,
) -> Result<transport::Request> {
    with_native_client(session, None, |selected, _, entry| {
        if !Arc::ptr_eq(selected, original)
            || entry.active.as_deref() == Some(sandbox::SLOT)
            || selected.guest.get().is_some()
        {
            return None;
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Some(selected.submit(Frame::Call {
            id,
            name: "read".into(),
            input: serde_json::json!({"file_path":path, "limit":limit}),
            session_id: session.into(),
            message_id: "bash-receipt".into(),
            tool_call_id: format!("bash-receipt-{id}"),
            working_dir: None,
            bash_terminal_v1: None,
            read_only_checkout: crate::tool::session_policy::read_only_checkout(session),
            supervised_bash: false,
        }))
    })?
}

pub(super) async fn submit_native(
    session: &str,
    call: impl FnOnce(Option<PathBuf>) -> Frame,
) -> Result<(Arc<Client>, transport::Request)> {
    let (client, owner) = with_native_client(session, None, |client, _, entry| {
        Some((client.clone(), entry.sandbox_turn.clone()))
    })?;
    let ready = client.reachable().await;
    // Never convert a successful probe on an old stream into permission to
    // send a Call on a new one. A failed submit did not enqueue a Call.
    let request = with_native_client(session, Some(&owner), |selected, slot, entry| {
        if !ready || !Arc::ptr_eq(&client, selected) {
            return None;
        }
        let frame = call(slot.config.working_dir.clone());
        let result = if entry.active.as_deref() == Some(sandbox::SLOT) {
            let permit = owner.upgrade()?;
            sandbox::submit(session, selected, permit.workspace.as_ref(), frame)
        } else {
            client.submit(frame)
        };
        (result.is_ok() || client.online()).then_some(result)
    })??;
    Ok((client, request))
}

// Keep pool selection and command provenance in a single registry snapshot.
pub(super) enum Target<'a> {
    Local,
    Offline,
    Pool(&'a str, SessionWorkerConfig),
    Default(SessionWorkerConfig),
    Invalid(anyhow::Error),
}

pub(super) fn session_worker_config(session_id: &str) -> Target<'_> {
    let registered = SESSION_WORKERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .cloned();
    let route = policy::select(
        policy::scoped(session_id),
        worker_required(session_id),
        WORKER_MODE.load(Ordering::Relaxed),
        registered.as_ref().map(|cfg| cfg.command.is_empty()),
    );
    match route {
        policy::Route::Local => Target::Local,
        policy::Route::Offline => Target::Offline,
        policy::Route::Attached | policy::Route::DedicatedCommand => match registered {
            Some(cfg) => Target::Pool(session_id, cfg),
            None => Target::Offline,
        },
        policy::Route::Default => match worker_command() {
            Ok(Some(command)) => Target::Default(SessionWorkerConfig {
                command,
                working_dir: jcode_env::var_os(WORKDIR_ENV).map(PathBuf::from),
            }),
            Ok(None) => Target::Local,
            Err(error) => Target::Invalid(error),
        },
    }
}
