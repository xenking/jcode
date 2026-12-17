use anyhow::Result;
use iroh::endpoint::{RecvStream, SendStream};
use serde::{Serialize, de::DeserializeOwned};

use crate::server::harness_listener::federation::wire;

pub(super) async fn read_frame<T: DeserializeOwned>(recv: &mut RecvStream) -> Result<T> {
    let mut header = [0; 4];
    recv.read_exact(&mut header).await?;
    let mut body = vec![0; wire::frame_len(header)?];
    recv.read_exact(&mut body).await?;
    Ok(wire::decode_frame(&body)?)
}

pub(super) async fn write_frame<T: Serialize>(send: &mut SendStream, value: &T) -> Result<()> {
    send.write_all(&wire::encode_frame(value)?).await?;
    Ok(())
}
