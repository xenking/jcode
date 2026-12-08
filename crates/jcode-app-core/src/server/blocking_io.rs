/// Run synchronous, filesystem-heavy work (session loads, agent setup) without
/// stalling the async worker it is called from. A reload reconnects dozens of
/// clients at once, and doing this work inline starved the runtime so even
/// tiny sessions waited seconds for their first History frame. Falls back to
/// inline execution on a current-thread runtime, where `block_in_place` panics.
pub(crate) fn run_blocking_io<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}
