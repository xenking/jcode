use super::*;

#[test]
fn invalid_dimensions_and_unexpected_launch_options_are_rejected() {
    assert!(size(0, 24).is_err());
    assert!(size(80, 161).is_err());
    assert!(size(80, 24).is_ok());
    assert!(
        serde_json::from_str::<Operation>(r#"{"op":"open","cols":80,"rows":24,"cwd":"/"}"#)
            .is_err()
    );
}

#[tokio::test]
async fn a_shell_is_bound_to_one_session_and_generation() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_str().unwrap();
    let mut connection = Connection::default();
    let open = Operation::Open { cols: 80, rows: 24 };
    let Reply::Opened { id } = connection.run("a", cwd, open.clone()).await.unwrap() else {
        panic!("expected an open terminal");
    };
    assert!(connection.run("a", cwd, open.clone()).await.is_err());
    assert!(
        connection
            .run("b", cwd, Operation::Read { id })
            .await
            .is_err()
    );
    assert!(
        connection
            .run(
                "a",
                cwd,
                Operation::Input {
                    id,
                    data: STANDARD.encode([0; MAX_INPUT + 1]),
                }
            )
            .await
            .is_err()
    );
    connection
        .run(
            "a",
            cwd,
            Operation::Resize {
                id,
                cols: 91,
                rows: 21,
            },
        )
        .await
        .unwrap();
    let input = b"stty size > size.txt\n";
    let result = connection
        .run(
            "a",
            cwd,
            Operation::Input {
                id,
                data: STANDARD.encode(input),
            },
        )
        .await
        .unwrap();
    assert_eq!(result, Reply::Written { bytes: input.len() });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !std::fs::read_to_string(root.path().join("size.txt"))
            .is_ok_and(|s| s.trim() == "21 91")
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    connection
        .run("a", cwd, Operation::Close { id })
        .await
        .unwrap();
    connection.run("a", cwd, open).await.unwrap();
    assert!(
        connection
            .run("a", cwd, Operation::Close { id })
            .await
            .is_err()
    );
    connection.close();
}
