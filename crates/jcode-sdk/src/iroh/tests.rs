use super::*;
use std::sync::Barrier;

fn private_endpoint() -> Builder {
    Endpoint::builder(presets::Minimal)
        .clear_address_lookup()
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .relay_mode(RelayMode::Disabled)
}

fn server() -> (
    Endpoint,
    EndpointAddr,
    std::sync::mpsc::Receiver<Connection>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let (node, address) = on_runtime("test peer", async move {
        let node = private_endpoint()
            .alpns(vec![IROH_HARNESS_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let address = EndpointAddr::new(node.id()).with_ip_addr(node.bound_sockets()[0]);
        let listener = node.clone();
        runtime().unwrap().spawn(async move {
            while let Some(incoming) = listener.accept().await {
                if let Ok(peer) = incoming.await
                    && tx.send(peer).is_err()
                {
                    break;
                }
            }
        });
        Ok((node, address))
    })
    .unwrap();
    (node, address, rx)
}

#[test]
fn concurrent_clients_share_one_connection_per_peer_and_release_their_endpoint() {
    let (a, first, accepted) = server();
    let (b, second, other) = server();
    let local = IrohEndpoint::bind(private_endpoint()).unwrap();
    let alive = Arc::downgrade(&local);
    let barrier = Barrier::new(6);
    let clients = std::thread::scope(|tasks| {
        let handles: Vec<_> = (0..6)
            .map(|_| {
                tasks.spawn(|| {
                    barrier.wait();
                    local.dial(first.clone()).unwrap()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect::<Vec<_>>()
    });
    let wait = Duration::from_secs(5);
    let first_peer = accepted.recv_timeout(wait).unwrap();
    assert!(
        clients
            .iter()
            .all(|c| Arc::ptr_eq(&c.connection, &clients[0].connection))
    );
    assert!(accepted.try_recv().is_err());
    let separate = local.dial(second).unwrap();
    let second_peer = other.recv_timeout(wait).unwrap();
    assert_eq!(first_peer.remote_id(), second_peer.remote_id());
    assert!(!Arc::ptr_eq(&clients[0].connection, &separate.connection));

    first_peer.close(1u32.into(), b"revoked");
    let previous = Arc::clone(&clients[0].connection);
    on_runtime("test revocation", async move {
        previous.closed().await;
        Ok(())
    })
    .unwrap();
    assert!(clients.iter().all(|c| c.close_reason().is_some()));
    assert!(separate.close_reason().is_none());
    let next = local.dial(first).unwrap();
    let _new_peer = accepted.recv_timeout(wait).unwrap();
    assert!(next.close_reason().is_none());

    drop((local, next, clients));
    assert!(alive.upgrade().is_some());
    drop(separate);
    assert!(alive.upgrade().is_none());
    on_runtime("stop test peers", async move {
        tokio::time::timeout(Duration::from_secs(2), second_peer.closed())
            .await
            .expect("the last endpoint owner must notify the peer");
        a.close().await;
        b.close().await;
        Ok(())
    })
    .unwrap();
}
