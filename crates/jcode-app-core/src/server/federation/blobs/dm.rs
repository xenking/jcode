mod share;

use std::{collections::HashSet, fmt::Write as _, future::Future, sync::Arc};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use jcode_federation_types::{
    AttachedDirectMessage, AttachmentOffer, Command, DaemonId, DirectMessage, Operation, Refusal,
    RefusalKind, Reply,
    blob::{MAX_BYTES, ObjectKind},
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
use super::{BlobStore, VerifiedBlob};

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

fn validate(attachments: &[AttachmentOffer]) -> Result<()> {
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
    Ok(())
}

pub(in super::super) async fn receive<W: Wakes, F>(
    inbox: Arc<Inbox<W>>,
    store: Arc<BlobStore>,
    peer: DaemonId,
    command: Command,
    mut pull: impl FnMut(AttachmentOffer) -> F,
) -> Reply
where
    F: Future<Output = Result<VerifiedBlob>>,
{
    let Operation::AttachedDirectMessage(dm) = &command.body else {
        return refuse(RefusalKind::Unsupported, "expected attachments");
    };
    if let Err(error) = validate(&dm.attachments) {
        return Reply::Refused(Refusal::new(RefusalKind::Unsupported, error.to_string()));
    }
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
    let reserve = {
        let store = store.clone();
        let offers = dm.attachments.clone();
        tokio::task::spawn_blocking(move || store.reserve_registration(&offers)).await
    };
    let registration = match reserve {
        Ok(Ok(Some(registration))) => registration,
        Ok(Ok(None)) => {
            return refuse(
                RefusalKind::AttachmentQuotaExceeded,
                "the receiver's registered attachment byte quota would be exceeded",
            );
        }
        Ok(Err(error)) => return unavailable(peer, error),
        Err(error) => return unavailable(peer, error.into()),
    };
    let mut verified = Vec::with_capacity(dm.attachments.len());
    for attachment in &dm.attachments {
        let fetched = async {
            let blob = pull(attachment.clone()).await?;
            ensure!(
                blob.matches(peer, attachment.permit, attachment.manifest.id()?),
                "downloaded object differs from attachment offer"
            );
            Ok(blob)
        }
        .await;
        match fetched {
            Ok(blob) => verified.push(blob),
            Err(error) => return unavailable(peer, error),
        }
    }
    match tokio::task::spawn_blocking(move || {
        let Operation::AttachedDirectMessage(dm) = &command.body else {
            return refuse(RefusalKind::Unsupported, "expected attachments");
        };
        inbox.commit(peer, &command, &dm.message, |address, message_id| {
            let mut input = presentation::recipient_input(address, &dm.message);
            for (offer, blob) in dm.attachments.iter().zip(&verified) {
                let media_type = &offer.manifest.media_type;
                if media_type.starts_with("image/") {
                    let bytes = blob.read()?;
                    ensure!(
                        sniff_provider_media_type(&bytes) == Some(media_type),
                        "DM image bytes do not match their declared type"
                    );
                    input
                        .images
                        .push((media_type.clone(), STANDARD.encode(bytes)));
                }
            }
            for (index, (offer, blob)) in dm.attachments.iter().zip(verified).enumerate() {
                let file = registration.register(&dm.message.to, message_id, index, offer, blob)?;
                if !offer.manifest.media_type.starts_with("image/") {
                    write!(
                        input.message,
                        "\n\n[Attached file: {:?}, {} bytes]",
                        file.path(),
                        offer.manifest.bytes
                    )?;
                }
            }
            Ok(input)
        })
    })
    .await
    {
        Ok(reply) => reply,
        Err(error) => unavailable(peer, error.into()),
    }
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
