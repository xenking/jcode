mod share;

use std::{collections::HashSet, fmt::Write as _, future::Future, sync::Arc};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jcode_federation_types::{
    AttachedDirectMessage, AttachmentOffer, Command, DaemonId, DirectMessage, Operation, Refusal,
    RefusalKind, Reply,
    blob::{MAX_BYTES, ObjectKind, TransferLimits},
};

use crate::{
    image_normalize::{MODEL_IMAGE_MAX_BYTES, is_provider_media_type, sniff_provider_media_type},
    message::ContentBlock,
    session::image_catalog,
};

use super::super::{
    inbox::{Inbox, Wakes},
    presentation,
};
use super::{AttachmentAttempt, BlobStore, VerifiedBlob, attempt, registered::Registration};

const MAX_ATTACHMENTS: usize = 8;

pub(in super::super) fn seal(
    store: &BlobStore,
    peer: DaemonId,
    mut message: DirectMessage,
) -> Result<Operation> {
    let (text, shares) = share::parse(&message.text)?;
    let images: Vec<_> = image_catalog::compose(message.from.as_str(), &text)?
        .into_iter()
        .flatten()
        .filter_map(|block| match block {
            ContentBlock::Image { media_type, data } => Some((media_type, data)),
            _ => None,
        })
        .collect();
    ensure!(
        shares.len() + images.len() <= MAX_ATTACHMENTS,
        "too many DM attachments"
    );
    message.text = text;
    if shares.is_empty() && images.is_empty() {
        return Ok(Operation::DirectMessage(message));
    }
    message.text = image_catalog::describe_markers(&message.text);
    let mut attachments = Vec::with_capacity(shares.len() + images.len());
    for (index, (media_type, data)) in images.into_iter().enumerate() {
        let bytes = STANDARD.decode(data)?;
        let (permit, manifest) = store.offer(
            peer,
            ObjectKind::Attachment,
            media_type,
            bytes.len() as u64,
            bytes.as_slice(),
        )?;
        attachments.push(AttachmentOffer {
            name: format!("image-{}", index + 1),
            permit,
            manifest,
        });
    }
    if !shares.is_empty() {
        let session = crate::session::Session::load(message.from.as_str())?;
        let cwd = session
            .working_dir()
            .context("the sending session has no working directory")?;
        for path in shares {
            let (name, file) = share::open(cwd.as_ref(), &path)?;
            let (permit, manifest) = store.offer(
                peer,
                ObjectKind::Attachment,
                "application/octet-stream".into(),
                file.metadata()?.len(),
                file,
            )?;
            attachments.push(AttachmentOffer {
                name,
                permit,
                manifest,
            });
        }
    }
    validate(&attachments)?;
    Ok(Operation::AttachedDirectMessage(AttachedDirectMessage {
        message,
        attachments,
    }))
}

fn validate(attachments: &[AttachmentOffer]) -> Result<u64> {
    ensure!(
        !attachments.is_empty() && attachments.len() <= MAX_ATTACHMENTS,
        "invalid DM attachment count"
    );
    let mut permits = HashSet::new();
    let mut total = 0;
    for offer in attachments {
        let manifest = &offer.manifest;
        ensure!(
            permits.insert(offer.permit),
            "repeated DM attachment permit"
        );
        ensure!(share::valid_name(&offer.name), "invalid DM attachment name");
        ensure!(
            manifest.kind == ObjectKind::Attachment && manifest.is_valid(),
            "invalid DM attachment manifest"
        );
        if manifest.media_type.starts_with("image/") {
            ensure!(
                is_provider_media_type(&manifest.media_type)
                    && manifest.bytes <= MODEL_IMAGE_MAX_BYTES as u64,
                "unsupported or oversized DM image"
            );
        }
        total += manifest.bytes;
    }
    ensure!(total <= MAX_BYTES, "DM attachment byte ceiling exceeded");
    Ok(total)
}

pub(in super::super) async fn receive<W: Wakes, F>(
    inbox: Arc<Inbox<W>>,
    store: Arc<BlobStore>,
    peer: DaemonId,
    command: Command,
    attempt: AttachmentAttempt,
    limits: impl Future<Output = Result<TransferLimits>>,
    mut pull: impl FnMut(AttachmentOffer) -> F,
) -> Reply
where
    F: Future<Output = Result<VerifiedBlob>>,
{
    let Operation::AttachedDirectMessage(dm) = &command.body else {
        return refuse(RefusalKind::Unsupported, "expected attachments");
    };
    let total = match validate(&dm.attachments) {
        Ok(total) => total,
        Err(error) => {
            return Reply::Refused(Refusal::new(RefusalKind::Unsupported, error.to_string()));
        }
    };
    let preflight = {
        let inbox = inbox.clone();
        let command = command.clone();
        let message = dm.message.clone();
        tokio::task::spawn_blocking(move || inbox.preflight(peer, &command, &message)).await
    };
    match preflight {
        Ok(Ok(())) => {}
        Ok(Err(reply)) => return reply,
        Err(error) => return unavailable(peer, error.into()),
    }
    if let Some(reply) = attempt.commit_refusal() {
        return reply;
    }
    let (registration, verified) = match tokio::time::timeout_at(attempt.deadline(), async {
        let offers = dm.attachments.clone();
        let registration = tokio::task::spawn_blocking(move || store.reserve_registration(&offers))
            .await.map_err(|error| unavailable(peer, error.into()))?
            .map_err(|error| unavailable(peer, error))?
            .ok_or_else(|| refuse(RefusalKind::AttachmentQuotaExceeded,
                "the receiver's registered attachment byte quota would be exceeded"))?;
        let limits = limits.await.map_err(|error| unavailable(peer, error))?;
        if let Some(reply) = attempt.commit_refusal() {
            return Err(reply);
        }
        let remaining = attempt.deadline().saturating_duration_since(tokio::time::Instant::now());
        let budget = limits.relay_budget(remaining);
        if !limits.direct && total > budget {
            return Err(Reply::Refused(Refusal::new(RefusalKind::AttachmentRelayLimit, format!(
                "This DM declares {total} attachment bytes, but the relay can send at most {budget} bytes before the deadline. Wait for a direct path or send a smaller extract or commit range."
            ))));
        }
        let mut verified = Vec::with_capacity(dm.attachments.len());
        for attachment in &dm.attachments {
            if let Some(reply) = attempt.commit_refusal() {
                return Err(reply);
            }
            let fetched = async {
                let blob = pull(attachment.clone()).await?;
                ensure!(blob.matches(peer, attachment.permit, attachment.manifest.id()?), "downloaded object differs from attachment offer");
                Ok(blob)
            }.await.map_err(|error| unavailable(peer, error))?;
            verified.push(fetched);
        }
        Ok((registration, verified))
    }).await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(reply)) => return reply,
        Err(_) => return attempt::expired(),
    };
    let op = command.op;
    match tokio::task::spawn_blocking(move || {
        commit_verified(&inbox, peer, command, registration, verified, || {
            attempt.commit_refusal()
        })
    })
    .await
    {
        Ok(reply) => reply,
        Err(error) => {
            crate::logging::error(&format!(
                "federation attachment commit task for {op}: {error:#}"
            ));
            Reply::OutcomeUnknown { op }
        }
    }
}

pub(super) fn commit_verified<W: Wakes>(
    inbox: &Inbox<W>,
    peer: DaemonId,
    command: Command,
    mut registration: Registration,
    verified: Vec<VerifiedBlob>,
    commit_refusal: impl Fn() -> Option<Reply>,
) -> Reply {
    let Operation::AttachedDirectMessage(dm) = &command.body else {
        return refuse(RefusalKind::Unsupported, "expected attachments");
    };
    let images = match verified_images(&dm.attachments, &verified) {
        Ok(images) => images,
        Err(error) => return unavailable(peer, error),
    };
    let reply = inbox.commit(
        peer,
        &command,
        &dm.message,
        commit_refusal,
        |address, message_id| {
            let mut input = presentation::recipient_input(address, &dm.message);
            input.images = images;
            for (index, (offer, blob)) in dm.attachments.iter().zip(verified).enumerate() {
                let path = registration.register(&dm.message.to, message_id, index, offer, blob)?;
                if !offer.manifest.media_type.starts_with("image/") {
                    write!(
                        input.message,
                        "\n\n[Attached file: {:?}, {} bytes]",
                        path, offer.manifest.bytes
                    )?;
                }
            }
            Ok(input)
        },
    );
    registration.finish(&reply);
    reply
}

fn verified_images(
    offers: &[AttachmentOffer],
    blobs: &[VerifiedBlob],
) -> Result<Vec<(String, String)>> {
    offers
        .iter()
        .zip(blobs)
        .filter(|(offer, _)| offer.manifest.media_type.starts_with("image/"))
        .map(|(offer, blob)| {
            let media_type = &offer.manifest.media_type;
            let bytes = blob.read()?;
            ensure!(
                sniff_provider_media_type(&bytes) == Some(media_type),
                "DM image bytes do not match their declared type"
            );
            Ok((media_type.clone(), STANDARD.encode(bytes)))
        })
        .collect()
}

fn unavailable(peer: DaemonId, error: anyhow::Error) -> Reply {
    crate::logging::warn(&format!("federation DM attachments from {peer}: {error:#}"));
    refuse(
        RefusalKind::Unavailable,
        "required attachments could not be fetched or verified",
    )
}

fn refuse(kind: RefusalKind, detail: &str) -> Reply {
    Reply::Refused(Refusal::new(kind, detail))
}
