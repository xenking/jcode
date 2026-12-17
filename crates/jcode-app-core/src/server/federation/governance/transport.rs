use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use jcode_federation_types::{decode_frame, encode_frame, frame_len, governance::Reply};
use serde::de::DeserializeOwned;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

const FRAME_DEADLINE: Duration = Duration::from_secs(6);

pub fn local_socket_path(daemon_socket: &Path) -> PathBuf {
    let mut name = daemon_socket.as_os_str().to_owned();
    name.push(".gov");
    PathBuf::from(name)
}

#[cfg(unix)]
pub(super) async fn listen_local<Fut>(
    daemon_socket: PathBuf,
    handle: impl Fn(tokio::net::UnixStream) -> Fut,
) -> Result<()>
where
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    use anyhow::ensure;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use tokio::{
        net::{UnixListener, UnixStream},
        task::JoinSet,
    };

    let path = local_socket_path(&daemon_socket);
    match std::fs::symlink_metadata(&path) {
        Ok(stale) => {
            ensure!(
                stale.uid() == jcode_sys::geteuid() && stale.file_type().is_socket(),
                "refusing to replace a foreign socket at {}",
                path.display()
            );
            match UnixStream::connect(&path).await {
                Ok(_) => anyhow::bail!("socket {} is already serving", path.display()),
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                    std::fs::remove_file(&path)?;
                }
                Err(error) => return Err(error).context("check existing governance socket"),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("check local governance socket"),
    }
    let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
            accepted = listener.accept(), if streams.len() < 64 => {
                let (stream, _) = accepted?;
                let exchange = handle(stream);
                streams.spawn(async move {
                    if let Err(error) = exchange.await {
                        crate::logging::debug(&format!("local governance stream ended: {error:#}"));
                    }
                });
            }
        }
    }
}

pub(super) async fn read<T: DeserializeOwned>(source: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let body = read_body(source)
        .await?
        .context("missing governance frame")?;
    Ok(decode_frame(&body)?)
}

pub(super) async fn read_body(source: &mut (impl AsyncRead + Unpin)) -> Result<Option<Vec<u8>>> {
    timeout(FRAME_DEADLINE, async {
        let mut header = [0; 4];
        let read = source.read(&mut header).await?;
        if read == 0 {
            return Ok(None);
        }
        if read < header.len() {
            source.read_exact(&mut header[read..]).await?;
        }
        let mut body = vec![0; frame_len(header)?];
        source.read_exact(&mut body).await?;
        Ok(Some(body))
    })
    .await
    .context("governance frame read deadline")?
}

pub(super) async fn write(sink: &mut (impl AsyncWrite + Unpin), reply: &Reply) -> Result<()> {
    timeout(FRAME_DEADLINE, sink.write_all(&encode_frame(reply)?))
        .await
        .context("governance frame write deadline")??;
    Ok(())
}
