use super::*;
use tokio::io::DuplexStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::protocol::Role as WebSocketRole;

async fn open(opens: &mpsc::Sender<DuplexStream>, capacity: usize) -> BufReader<DuplexStream> {
    let (tab, channel) = tokio::io::duplex(capacity);
    opens.send(channel).await.unwrap();
    BufReader::new(tab)
}

async fn exchange(tab: &mut BufReader<DuplexStream>, input: &str, expected: &str) {
    tab.get_mut().write_all(input.as_bytes()).await.unwrap();
    let mut reply = String::new();
    tab.read_line(&mut reply).await.unwrap();
    assert_eq!(reply, expected);
}

#[tokio::test]
async fn closing_a_channel_delivers_its_final_reply_and_leaves_peers_live() {
    timeout(Duration::from_secs(5), async {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let client_ws =
            WebSocketStream::from_raw_socket(client_io, WebSocketRole::Client, None).await;
        let server_ws =
            WebSocketStream::from_raw_socket(server_io, WebSocketRole::Server, None).await;
        let server_task = tokio::spawn(server(
            server_ws,
            |stream| async move {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                while stream.read_line(&mut line).await.unwrap() != 0 {
                    stream.get_mut().write_all(line.as_bytes()).await.unwrap();
                    if line == "detach\n" {
                        break;
                    }
                    line.clear();
                }
            },
            |line| match line {
                "detach" => Some("last reply".into()),
                _ => None,
            },
        ));
        let (opens, streams) = mpsc::channel(16);
        let client_task = tokio::spawn(client(client_ws, streams));
        let mut first = open(&opens, 16).await;
        let mut second = open(&opens, 16).await;
        let history = format!("x{}\n", "🚀".repeat(CHUNK_BYTES));
        tokio::join!(
            exchange(&mut first, &history, &history),
            exchange(&mut second, "first ping\n", "first ping\n"),
        );
        exchange(&mut first, "detach\n", "last reply\n").await;
        assert_eq!(first.read_line(&mut String::new()).await.unwrap(), 0);
        exchange(&mut second, "second ping\n", "second ping\n").await;
        drop(opens);
        assert_eq!(second.read_line(&mut String::new()).await.unwrap(), 0);
        client_task.await.unwrap();
        server_task.await.unwrap();
    })
    .await
    .expect("logical and physical shutdown did not finish");
}

#[tokio::test]
async fn a_paused_reader_can_resume_a_large_history() {
    timeout(Duration::from_secs(5), async {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let client_ws =
            WebSocketStream::from_raw_socket(client_io, WebSocketRole::Client, None).await;
        let mut server_ws =
            WebSocketStream::from_raw_socket(server_io, WebSocketRole::Server, None).await;
        let (opens, streams) = mpsc::channel(1);
        let client_task = tokio::spawn(client(client_ws, streams));
        let mut tab = open(&opens, CHUNK_BYTES).await;
        let Message::Binary(open) = server_ws.next().await.unwrap().unwrap() else {
            panic!("expected a channel open");
        };
        assert_eq!(open, prefix(OPEN, 1));

        let history = format!("{}\n", "x".repeat(20 * 1024 * 1024));
        let (queued, backlog) = oneshot::channel();
        let send = async {
            let mut queued = Some(queued);
            for (index, chunk) in history.as_bytes().chunks(CHUNK_BYTES).enumerate() {
                let mut frame = prefix(DATA, 1);
                frame.extend_from_slice(chunk);
                server_ws.send(Message::Binary(frame)).await.unwrap();
                if index == 63 {
                    queued.take().unwrap().send(()).unwrap();
                }
            }
        };
        let receive = async {
            backlog.await.unwrap();
            // Let the next chunk reach the full channel before reading its backlog.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut reply = String::new();
            tab.read_line(&mut reply).await.unwrap();
            assert_eq!(reply.len(), history.len());
            assert!(reply == history);
        };
        tokio::join!(send, receive);
        drop(opens);
        client_task.await.unwrap();
    })
    .await
    .expect("the paused reader did not receive its history");
}

#[tokio::test]
async fn an_unread_channel_does_not_block_another_tabs_reply() {
    timeout(Duration::from_secs(5), async {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let client_ws =
            WebSocketStream::from_raw_socket(client_io, WebSocketRole::Client, None).await;
        let server_ws =
            WebSocketStream::from_raw_socket(server_io, WebSocketRole::Server, None).await;
        let (flood_tx, flood_rx) = oneshot::channel::<()>();
        let mut flood_tx = Some(flood_tx);
        let server_task = tokio::spawn(server(
            server_ws,
            move |stream| {
                let closed = flood_tx.take();
                async move {
                    let mut stream = BufReader::new(stream);
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    if let Some(closed) = closed {
                        // Drop the signal when the channel ends, including if its bridge is cancelled.
                        let _closed = closed;
                        assert_eq!(line, "flood\n");
                        let payload = format!("{}\n", "x".repeat(8192));
                        for _ in 0..1024 {
                            if stream
                                .get_mut()
                                .write_all(payload.as_bytes())
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    } else {
                        stream.get_mut().write_all(line.as_bytes()).await.unwrap();
                    }
                }
            },
            |_| None,
        ));
        let (opens, streams) = mpsc::channel(16);
        let client_task = tokio::spawn(client(client_ws, streams));
        let mut slow = open(&opens, 32).await;
        slow.get_mut().write_all(b"flood\n").await.unwrap();
        assert!(flood_rx.await.is_err());
        let mut healthy = open(&opens, 32).await;
        exchange(&mut healthy, "still responding\n", "still responding\n").await;
        drop(opens);
        client_task.await.unwrap();
        server_task.await.unwrap();
    })
    .await
    .expect("one stalled channel stalled the whole socket");
}
