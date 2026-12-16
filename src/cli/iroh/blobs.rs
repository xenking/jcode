use std::{num::NonZeroU32, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
};
use tokio::{
    sync::{Mutex, OnceCell},
    time::{Instant, sleep_until, timeout},
};

pub(super) use crate::server::harness_listener::federation::blobs::BlobStore;
use crate::server::harness_listener::federation::blobs::{OpenBlob, VerifiedBlob, chunk_len};
use crate::server::harness_listener::federation::wire::{
    AttachmentOffer, DaemonId,
    blob::{ALPN, CHUNK_BYTES, Pull, Reply, Request, STREAM_HEADROOM, TransferLimits},
};

use super::frames::{read_frame, write_frame};

const RELAY_SLICE: usize = 4 * 1024;

/// Reserve capacity for control on the relay, without imposing a rate cap
/// on direct IP paths. The budget is shared by this endpoint's streams.
pub(super) struct RelayPacer {
    next: Mutex<Option<Instant>>,
    transfer: Mutex<()>,
    kib_per_second: NonZeroU32,
}

fn direct(connection: &Connection) -> bool {
    connection
        .paths()
        .iter()
        .find(|path| path.is_selected())
        .is_some_and(|path| path.remote_addr().is_ip())
}

fn chunk_deadline(limits: TransferLimits, bytes: usize) -> Duration {
    if limits.direct {
        STREAM_HEADROOM
    } else {
        STREAM_HEADROOM.max(limits.relay_time(bytes) + Duration::from_secs(2))
    }
}

impl RelayPacer {
    pub(super) fn new(kib_per_second: NonZeroU32) -> Self {
        Self {
            next: Mutex::default(),
            transfer: Mutex::default(),
            kib_per_second,
        }
    }

    fn limits(&self, connection: &Connection) -> TransferLimits {
        TransferLimits {
            direct: direct(connection),
            relay_kib_per_sec: self.kib_per_second,
        }
    }

    async fn send_blob(
        &self,
        connection: &Connection,
        send: &mut SendStream,
        mut source: OpenBlob,
    ) -> Result<Option<u64>> {
        let _relay_slot = if direct(connection) {
            None
        } else if let Ok(slot) = self.transfer.try_lock() {
            Some(slot)
        } else {
            timeout(STREAM_HEADROOM, write_frame(send, &Reply::Refused)).await??;
            return Ok(None);
        };

        let bytes = source.remaining_bytes();
        send.set_priority(-1)?;
        timeout(
            STREAM_HEADROOM,
            write_frame(send, &Reply::Accepted { bytes }),
        )
        .await??;
        let mut buffer = vec![0; CHUNK_BYTES];
        while source.remaining_bytes() != 0 {
            let budget =
                chunk_deadline(self.limits(connection), chunk_len(source.remaining_bytes()));
            timeout(budget, async {
                let len = source.read_chunk(&mut buffer).await?;
                self.write(connection, send, &buffer[..len]).await
            })
            .await
            .context("blob chunk send deadline")??;
        }
        Ok(Some(bytes))
    }

    async fn write(
        &self,
        connection: &Connection,
        send: &mut SendStream,
        mut data: &[u8],
    ) -> Result<()> {
        while !data.is_empty() {
            let limits = self.limits(connection);
            if limits.direct {
                send.write_all(data).await?;
                return Ok(());
            }
            let len = data.len().min(RELAY_SLICE);
            let mut next = self.next.lock().await;
            if let Some(next) = *next {
                sleep_until(next).await;
            }
            *next = Some(Instant::now() + limits.relay_time(len));
            drop(next);
            send.write_all(&data[..len]).await?;
            data = &data[len..];
        }
        Ok(())
    }
}

pub(super) async fn serve(
    peer: DaemonId,
    store: Arc<BlobStore>,
    connection: Connection,
    pacer: Arc<RelayPacer>,
    mut send: SendStream,
    mut recv: RecvStream,
) {
    if let Err(error) = serve_request(peer, store, &connection, &pacer, &mut send, &mut recv).await
    {
        crate::logging::debug(&format!("iroh blob stream from {peer} ended: {error:#}"));
        if let Err(error) = send.reset(3u32.into()) {
            crate::logging::debug(&format!("could not reset blob stream: {error}"));
        }
    }
}

async fn serve_request(
    peer: DaemonId,
    store: Arc<BlobStore>,
    connection: &Connection,
    pacer: &RelayPacer,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<()> {
    let request = timeout(STREAM_HEADROOM, read_frame::<Request>(recv))
        .await
        .context("blob request deadline")??;
    match request {
        Request::Ping => timeout(STREAM_HEADROOM, write_frame(send, &Reply::Pong)).await??,
        Request::Limits => {
            timeout(
                STREAM_HEADROOM,
                write_frame(send, &Reply::Limits(pacer.limits(connection))),
            )
            .await??
        }
        Request::Pull(pull) => {
            let source = tokio::task::spawn_blocking(move || store.open_pull(peer, pull)).await?;
            match source {
                Ok(source) => {
                    if let Some(bytes) = pacer.send_blob(connection, send, source).await? {
                        crate::logging::event_info(
                            "FEDERATION_BLOB_SENT",
                            vec![
                                ("peer", peer.to_string()),
                                ("bytes", bytes.to_string()),
                                ("prefix_chunks", pull.prefix.to_string()),
                                ("path", selected_path(connection)),
                            ],
                        );
                    }
                }
                Err(error) => {
                    crate::logging::debug(&format!("blob pull refused for {peer}: {error:#}"));
                    timeout(STREAM_HEADROOM, write_frame(send, &Reply::Refused)).await??;
                }
            }
        }
    }
    send.finish()?;
    Ok(())
}

fn selected_path(connection: &Connection) -> String {
    connection
        .paths()
        .iter()
        .find(|path| path.is_selected())
        .map_or_else(
            || "unselected".into(),
            |path| format!("{:?}", path.remote_addr()),
        )
}

pub(super) struct Fetcher {
    endpoint: Endpoint,
    store: Arc<BlobStore>,
    peer: DaemonId,
    connection: OnceCell<BlobConnection>,
}

struct BlobConnection {
    connection: Connection,
    limits: TransferLimits,
}

impl Fetcher {
    pub(super) fn new(endpoint: Endpoint, store: Arc<BlobStore>, peer: DaemonId) -> Self {
        Self {
            endpoint,
            store,
            peer,
            connection: OnceCell::new(),
        }
    }

    pub(super) async fn limits(&self) -> Result<TransferLimits> {
        self.connection().await.map(|route| route.limits)
    }

    async fn connection(&self) -> Result<&BlobConnection> {
        let peer = self.peer;
        self.connection
            .get_or_try_init(|| async {
                let id = EndpointId::from_bytes(peer.as_bytes())?;
                let connection = timeout(
                    STREAM_HEADROOM,
                    self.endpoint.connect(EndpointAddr::new(id), ALPN),
                )
                .await
                .context("blob connection deadline")??;
                let mut limits = peer_limits(&connection).await?;
                // Dialing may first use the relay while iroh probes direct paths.
                // Do not open a bulk stream while this classification is pending.
                if !limits.direct || !direct(&connection) {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    limits = peer_limits(&connection).await?;
                }
                limits.direct &= direct(&connection);
                Ok(BlobConnection { connection, limits })
            })
            .await
    }

    pub(super) async fn pull(&self, offer: AttachmentOffer) -> Result<VerifiedBlob> {
        let peer = self.peer;
        let route = self.connection().await?;
        let connection = &route.connection;
        let (permit, object) = (offer.permit, offer.manifest.id()?);
        let store = self.store.clone();
        let mut stage =
            tokio::task::spawn_blocking(move || store.stage(peer, permit, offer.manifest))
                .await??;
        let pull = Pull {
            permit,
            object,
            prefix: stage.prefix(),
        };
        let expected = stage.remaining_bytes();
        let started = Instant::now();
        let mut recv = timeout(STREAM_HEADROOM, async {
            let (mut send, mut recv) = connection.open_bi().await?;
            write_frame(&mut send, &Request::Pull(pull)).await?;
            send.finish()?;
            let reply = read_frame::<Reply>(&mut recv).await?;
            ensure!(
                reply == (Reply::Accepted { bytes: expected }),
                "blob pull denied or length differs from manifest"
            );
            Ok::<_, anyhow::Error>(recv)
        })
        .await
        .context("blob pull header deadline")??;
        let mut buffer = vec![0; CHUNK_BYTES];
        while stage.remaining_bytes() != 0 {
            let len = chunk_len(stage.remaining_bytes());
            let mut limits = route.limits;
            limits.direct &= direct(connection);
            timeout(
                chunk_deadline(limits, len),
                recv.read_exact(&mut buffer[..len]),
            )
            .await
            .context("blob chunk receive deadline")??;
            (stage, buffer) = tokio::task::spawn_blocking(move || {
                stage.accept(&buffer[..len])?;
                Ok::<_, anyhow::Error>((stage, buffer))
            })
            .await??;
        }
        ensure!(
            timeout(STREAM_HEADROOM, recv.read(&mut buffer[..1]))
                .await??
                .is_none(),
            "unexpected extra blob bytes"
        );
        let verified = tokio::task::spawn_blocking(move || stage.verify()).await??;
        crate::logging::event_info(
            "FEDERATION_BLOB_VERIFIED",
            vec![
                ("peer", peer.to_string()),
                ("bytes", expected.to_string()),
                ("prefix_chunks", pull.prefix.to_string()),
                ("path", selected_path(connection)),
                ("transfer_us", started.elapsed().as_micros().to_string()),
            ],
        );
        Ok(verified)
    }
}

async fn peer_limits(connection: &Connection) -> Result<TransferLimits> {
    timeout(STREAM_HEADROOM, async {
        let (mut send, mut recv) = connection.open_bi().await?;
        write_frame(&mut send, &Request::Limits).await?;
        send.finish()?;
        match read_frame::<Reply>(&mut recv).await? {
            Reply::Limits(limits) => Ok(limits),
            other => anyhow::bail!("expected blob transfer limits, got {other:?}"),
        }
    })
    .await
    .context("blob limits deadline")?
}
