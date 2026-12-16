use crate::allocator;
use tokio::io::AsyncBufReadExt;

/// Frames above this size are transient (history, transcripts, file reads).
/// Their buffers are released instead of pinning that capacity for the rest
/// of the connection, and the allocator is asked to return the pages.
pub(super) const LARGE_FRAME_BYTES: usize = 256 * 1024;

pub(super) fn release_large_frame(buffer: &mut Vec<u8>) {
    if buffer.capacity() > LARGE_FRAME_BYTES {
        *buffer = Vec::new();
        allocator::trim();
    }
}

/// Largest single request frame accepted from an API client, in bytes.
///
/// `read_line` grows its buffer until it finds a newline, so a client that
/// never sends one makes the bridge allocate without bound: one connection can
/// exhaust the host's memory, and the bridge serves every client on the
/// machine. A 32 MiB aggregate PDF budget expands to ~43 MiB of base64,
/// so 64 MiB leaves room for metadata while retaining a finite frame bound.
pub(super) const MAX_FRAME_BYTES: u64 = 64 * 1024 * 1024;

/// Read one newline-delimited frame, refusing to buffer more than
/// `MAX_FRAME_BYTES`. Returns `Ok(0)` at end of stream, like `read_line`.
pub(super) async fn read_frame<R>(reader: &mut R, line: &mut String) -> std::io::Result<usize>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    line.clear();
    let mut limited = tokio::io::AsyncReadExt::take(reader, MAX_FRAME_BYTES);
    let read = limited.read_line(line).await?;
    // A full buffer with no terminator means the frame exceeded the cap (or is
    // exactly at it and unterminated); either way it cannot be trusted.
    if read as u64 == MAX_FRAME_BYTES && !line.ends_with('\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame exceeds {MAX_FRAME_BYTES} byte limit"),
        ));
    }
    Ok(read)
}

/// Cancellation-safe variant for the multiplexed client loop. Tokio guarantees
/// `read_until` retains bytes already appended to `frame` when another select
/// branch wins, unlike `read_line` with a temporary String.
pub(super) async fn read_frame_bytes<R>(
    reader: &mut R,
    frame: &mut Vec<u8>,
) -> std::io::Result<usize>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    // A cancelled read retains its prefix. Limit the remaining bytes, not
    // each invocation separately, or repeated cancellation defeats the cap.
    let remaining = MAX_FRAME_BYTES.saturating_sub(frame.len() as u64);
    let mut limited = tokio::io::AsyncReadExt::take(reader, remaining);
    limited.read_until(b'\n', frame).await?;
    if frame.len() as u64 >= MAX_FRAME_BYTES && !frame.ends_with(b"\n") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("frame exceeds {MAX_FRAME_BYTES} byte limit"),
        ));
    }
    Ok(frame.len())
}
