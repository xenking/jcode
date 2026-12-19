//! Exercise the governance ALPN without routing through an owner's SDK client.
//! Read JSON request lines from stdin and print replies as JSON lines.

#[cfg(not(feature = "iroh"))]
fn main() {
    eprintln!("Rebuild governance_probe with --features iroh");
    std::process::exit(2);
}

#[cfg(feature = "iroh")]
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    use std::{
        io::{self, BufRead, Read, Write},
        time::Duration,
    };

    use anyhow::Context;
    use iroh::{Endpoint, endpoint::presets};
    use iroh_tickets::endpoint::EndpointTicket;
    use jcode_sdk::IrohIdentity;
    use tokio::time::timeout;

    const ALPN: &[u8] = b"jcode/governance/1";
    let home = std::path::PathBuf::from(
        jcode_env::var_os("JCODE_HOME").context("set a private JCODE_HOME")?,
    );
    let identity = IrohIdentity::load_or_create(&home)?;
    let target = std::env::args()
        .nth(1)
        .context("use identity or pass an endpoint ticket")?;
    if target == "identity" {
        println!("{}", identity.endpoint_id());
        return Ok(());
    }

    let ticket: EndpointTicket = target.parse()?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(identity.into_secret_key())
        .bind()
        .await?;
    let connection = timeout(Duration::from_secs(15), endpoint.connect(ticket, ALPN)).await??;
    let (mut send, mut recv) = connection.open_bi().await?;
    if std::env::args().nth(2).as_deref() == Some("--framed") {
        let mut frames = Vec::new();
        io::stdin().take(4 << 20).read_to_end(&mut frames)?;
        send.write_all(&frames).await?;
    } else {
        let lines = io::stdin()
            .lock()
            .lines()
            .collect::<std::io::Result<Vec<_>>>()?;
        for line in lines {
            let bytes = line.trim().as_bytes();
            anyhow::ensure!(bytes.len() <= 1 << 20, "oversized frame");
            send.write_all(&u32::try_from(bytes.len())?.to_be_bytes())
                .await?;
            send.write_all(bytes).await?;
        }
    }
    send.finish()?;
    let mut stdout = io::stdout().lock();
    loop {
        let mut header = [0; 4];
        // EOF after a one-shot reply is normal; heartbeat loss is not EOF.
        match timeout(Duration::from_secs(6), recv.read(&mut header[..1])).await?? {
            Some(1) => {}
            None => break,
            Some(count) => anyhow::bail!("read {count} bytes of a frame header"),
        }
        timeout(Duration::from_secs(6), recv.read_exact(&mut header[1..])).await??;
        let size = u32::from_be_bytes(header) as usize;
        anyhow::ensure!(size <= 1 << 20, "oversized reply");
        let mut body = vec![0; size];
        timeout(Duration::from_secs(6), recv.read_exact(&mut body)).await??;
        stdout.write_all(&body)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }
    Ok(())
}
