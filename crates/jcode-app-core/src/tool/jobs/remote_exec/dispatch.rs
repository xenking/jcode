use super::*;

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
