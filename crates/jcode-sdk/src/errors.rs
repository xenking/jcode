pub use jcode_sdk_core::{Error, ErrorKind, PairedFailure, Result};

pub(crate) fn classify_ask_response_error(mut error: Error) -> Error {
    if error.kind == ErrorKind::Harness(jcode_harness_api::ErrorCode::AskNotPending)
        || (error.kind == ErrorKind::Harness(jcode_harness_api::ErrorCode::Internal)
            && error.message
                == "The input request is no longer pending on this connection; your answer was not accepted")
    {
        error.kind = ErrorKind::AskNotPending;
    }
    error
}
