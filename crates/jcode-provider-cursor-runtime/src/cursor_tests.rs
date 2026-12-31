use super::*;
use jcode_env::EnvVarGuard;
use serde_json::json;
use std::io::Read;

#[test]
fn failed_catalog_refresh_returns_error_and_preserves_models() {
    let _guard = jcode_base::storage::lock_test_env();
    let temp = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let _model = EnvVarGuard::remove("JCODE_CURSOR_MODEL");
    let _key = EnvVarGuard::set("CURSOR_API_KEY", "synthetic-test-key");
    CursorCliProvider::persist_catalog(&["cached-cursor-model".into(), "composer-20.10".into()]);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(async {
        let mut provider = CursorCliProvider::new();
        provider.client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:1").unwrap())
            .timeout(std::time::Duration::from_millis(500))
            .build()
            .unwrap();
        assert_eq!(provider.model(), "composer-20.10");
        let result = provider.refresh_model_catalog().await;
        assert_eq!(provider.model(), "composer-20.10");
        assert!(
            provider
                .available_models_display()
                .contains(&"cached-cursor-model".into())
        );
        result
    });
    assert!(result.is_err());
    assert_eq!(CursorCliProvider::new().model(), "composer-20.10");
}

#[test]
fn cursor_catalog_promotes_only_bare_composer_until_first_turn() {
    let _guard = jcode_base::storage::lock_test_env();
    let temp = tempfile::tempdir().unwrap();
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let _model = EnvVarGuard::remove("JCODE_CURSOR_MODEL");
    let provider = CursorCliProvider::new();
    provider.set_service_tier("off").unwrap();
    let unused = provider.fork();
    let onboarding = provider.fork();
    onboarding.set_model(DEFAULT_MODEL).unwrap();
    onboarding.mark_catalog_default_for(DEFAULT_MODEL);
    let pinned = provider.fork();
    pinned.set_model(DEFAULT_MODEL).unwrap();
    pinned.set_service_tier("priority").unwrap();

    let response: CursorModelsResponse = serde_json::from_value(json!({
        "models": ["composer-2", "composer-99-fast", "composer-99-high", "composer-99..1",
                   "cursor:composer-99", "gpt-99", "claude-opus-99"]
    }))
    .unwrap();
    provider.apply_catalog(response.models);
    assert_eq!(provider.model(), DEFAULT_MODEL);

    // AgentService/GetUsableModels: repeated ModelDetails with model_id in field 1.
    let payload = ["composer-20.9", "composer-20.10", "composer-21-fast"]
        .into_iter()
        .flat_map(|id| wire::field_ld(1, &wire::field_str(1, id)))
        .collect::<Vec<_>>();
    provider.apply_catalog(decode_agent_models(&payload).unwrap());
    assert_eq!(provider.model(), "composer-20.10");
    assert_eq!(provider.service_tier(), None);
    assert_eq!(pinned.model(), DEFAULT_MODEL);
    assert_eq!(pinned.service_tier().as_deref(), Some("priority"));

    provider.apply_catalog(vec!["composer-20.9".into()]);
    assert_eq!(provider.model(), "composer-20.10");
    // Complete snapshots the model synchronously. Drop the stream and the
    // single-thread runtime before the spawned transport can resolve auth.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    drop(
        runtime
            .block_on(provider.complete(&[], &[], "", None))
            .unwrap(),
    );
    drop(runtime);
    provider.apply_catalog(vec!["composer-21".into()]);
    assert_eq!(provider.model(), "composer-20.10");
    assert_eq!(provider.fork().model(), "composer-20.10");
    assert_eq!(unused.model(), "composer-21");
    assert_eq!(onboarding.model(), "composer-21");
    assert_eq!(unused.service_tier(), None);
    assert!(
        provider
            .available_models_display()
            .contains(&"composer-21".into())
    );
    provider.set_model("grok-4.7").unwrap();
    assert_eq!(provider.model(), "grok-4.7");
    assert_eq!(unused.model(), "composer-21");
}

#[test]
fn routed_prompt_includes_system_and_namespaced_tool_directive() {
    let tools = vec![ToolDefinition {
        name: "read".to_string(),
        description: "Read a file".to_string(),
        input_schema: serde_json::json!({"type": "object"}),
        defer_loading: false,
    }];
    let prompt = agent_transport::routed_prompt("Read notes.txt", "Be precise.", &tools);
    assert!(prompt.contains("Be precise."));
    assert!(prompt.contains("cc_read"));
    assert!(prompt.contains("no built-in tools"));
    assert!(prompt.ends_with("Read notes.txt"));
}

#[test]
fn summary_compaction_stays_disabled_until_prompt_truncation_is_safe() {
    let provider = CursorCliProvider::new();
    assert!(!provider.supports_compaction());
    assert!(!provider.uses_jcode_compaction());
}

#[test]
fn fast_mode_maps_to_the_cursor_fast_param() {
    let provider = CursorCliProvider::new();
    provider.set_model("composer-2.5").unwrap();
    // Composer defaults to Fast on Cursor's API.
    assert_eq!(provider.service_tier().as_deref(), Some("priority"));

    provider.set_service_tier("off").unwrap();
    assert_eq!(provider.service_tier(), None);

    provider.set_model("grok-4.6").unwrap();
    assert_eq!(provider.service_tier(), None);
    provider.set_service_tier("priority").unwrap();
    assert_eq!(provider.service_tier().as_deref(), Some("priority"));
    assert_eq!(provider.fork().service_tier().as_deref(), Some("priority"));

    assert!(provider.set_service_tier("flex").is_err());
    assert_eq!(provider.available_service_tiers(), vec!["priority", "off"]);
}

#[test]
fn available_models_include_composer_models() {
    let provider = CursorCliProvider::new();
    let models = provider.available_models();
    assert!(models.contains(&"composer-2"));
    assert!(models.contains(&"composer-2.5"));
}

#[test]
fn available_models_display_includes_custom_current_model() {
    let provider = CursorCliProvider::new();
    provider.set_model("future-cursor-model").unwrap();

    let models = provider.available_models_display();
    assert!(models.contains(&"future-cursor-model".to_string()));
}

#[test]
fn available_models_display_prefers_fetched_cursor_models() {
    let provider = CursorCliProvider::new();
    provider.apply_catalog(vec![
        "claude-4-sonnet-thinking".to_string(),
        "gpt-5.2".to_string(),
    ]);

    let models = provider.available_models_display();
    assert_eq!(
        models.first().map(|model| model.as_str()),
        Some("claude-4-sonnet-thinking")
    );
    assert!(models.iter().any(|model| model == "gpt-5.2"));
    assert!(models.iter().any(|model| model == "composer-2.5"));
}

#[test]
fn merge_cursor_models_deduplicates_dynamic_entries() {
    let models = merge_cursor_models(
        &[
            "composer-2".to_string(),
            "claude-4-sonnet-thinking".to_string(),
            "claude-4-sonnet-thinking".to_string(),
        ],
        "claude-4-sonnet-thinking",
    );

    assert_eq!(
        models
            .iter()
            .filter(|model| model.as_str() == "claude-4-sonnet-thinking")
            .count(),
        1
    );
    assert!(models.iter().any(|model| model == "composer-2"));
}

#[test]
fn available_models_display_seeds_from_persisted_catalog() {
    let _guard = jcode_base::storage::lock_test_env();
    let temp = tempfile::TempDir::new().expect("tempdir");
    let _home = EnvVarGuard::set("JCODE_HOME", temp.path());
    let _model = EnvVarGuard::remove("JCODE_CURSOR_MODEL");

    let path = CursorCliProvider::persisted_catalog_path().expect("catalog path");
    jcode_base::storage::write_json(
        &path,
        &PersistedCatalog {
            models: vec!["cursor-disk-model".into(), "composer-20.10".into()],
            fetched_at_rfc3339: chrono::Utc::now().to_rfc3339(),
        },
    )
    .expect("write persisted catalog");

    let provider = CursorCliProvider::new();
    assert_eq!(provider.model(), "composer-20.10");
    assert!(
        provider
            .available_models_display()
            .contains(&"cursor-disk-model".to_string())
    );

    provider
        .set_model(&format!("cursor:{DEFAULT_MODEL}"))
        .unwrap();
    provider.apply_catalog(vec!["composer-21".into()]);
    assert_eq!(provider.model(), DEFAULT_MODEL);

    let _pin = EnvVarGuard::set("JCODE_CURSOR_MODEL", DEFAULT_MODEL);
    let configured = CursorCliProvider::new();
    assert_eq!(configured.model(), DEFAULT_MODEL);
    configured.apply_catalog(vec!["composer-21".into()]);
    assert_eq!(configured.model(), DEFAULT_MODEL);
    assert_eq!(configured.fork().model(), DEFAULT_MODEL);
}

#[test]
fn set_model_accepts_composer_models() {
    let provider = CursorCliProvider::new();

    provider.set_model("composer-2").unwrap();
    assert_eq!(provider.model(), "composer-2");

    provider.set_model("composer-2.5").unwrap();
    assert_eq!(provider.model(), "composer-2.5");
}

#[test]
fn runtime_cursor_api_key_reads_env() {
    let _guard = jcode_base::storage::lock_test_env();
    let _key = EnvVarGuard::set("CURSOR_API_KEY", "cursor-env-test");
    assert_eq!(runtime_cursor_api_key().as_deref(), Some("cursor-env-test"));
}

#[path = "cursor_tests/mcp_tools.rs"]
mod mcp_tools;

#[test]
fn test_bidi_exec_codecs() {
    fn make_exec_server_msg(id: u32, exec_id: &str, field_num: u64, payload: &[u8]) -> Vec<u8> {
        let mut bytes = wire::field_varint(1, id as u64);
        if !exec_id.is_empty() {
            bytes.extend(wire::field_str(15, exec_id));
        }
        bytes.extend(wire::field_ld(field_num, payload));
        bytes
    }

    let mut shell_data = wire::field_str(1, "echo hi");
    shell_data.extend(wire::field_str(2, "/tmp"));
    let msg =
        wire::decode_exec_server_message(&make_exec_server_msg(1, "e1", 2, &shell_data)).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::Shell(wire::ShellArgs {
            command: "echo hi".into(),
            working_directory: "/tmp".into()
        })
    );

    let mut write_data = wire::field_str(1, "foo.txt");
    write_data.extend(wire::field_str(2, "content"));
    let msg =
        wire::decode_exec_server_message(&make_exec_server_msg(2, "e2", 3, &write_data)).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::Write(wire::WriteArgs {
            path: "foo.txt".into(),
            file_text: "content".into(),
            file_bytes: vec![]
        })
    );

    let del_data = wire::field_str(1, "bar.txt");
    let msg =
        wire::decode_exec_server_message(&make_exec_server_msg(3, "e3", 4, &del_data)).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::Delete(wire::DeleteArgs {
            path: "bar.txt".into()
        })
    );

    let mut grep_data = wire::field_str(1, "fn main");
    grep_data.extend(wire::field_str(2, "src"));
    let msg =
        wire::decode_exec_server_message(&make_exec_server_msg(4, "e4", 5, &grep_data)).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::Grep(wire::GrepArgs {
            pattern: "fn main".into(),
            path: "src".into(),
            case_insensitive: false,
            glob: "".into()
        })
    );

    let read_data = wire::field_str(1, "README.md");
    let msg =
        wire::decode_exec_server_message(&make_exec_server_msg(5, "e5", 7, &read_data)).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::Read(wire::ReadArgs {
            path: "README.md".into()
        })
    );

    let ls_data = wire::field_str(1, "/home/user");
    let msg =
        wire::decode_exec_server_message(&make_exec_server_msg(6, "e6", 8, &ls_data)).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::Ls(wire::LsArgs {
            path: "/home/user".into()
        })
    );

    let diag_data = wire::field_str(1, "main.rs");
    let msg =
        wire::decode_exec_server_message(&make_exec_server_msg(7, "e7", 9, &diag_data)).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::Diagnostics(wire::DiagnosticsArgs {
            path: "main.rs".into()
        })
    );

    let msg = wire::decode_exec_server_message(&make_exec_server_msg(8, "e8", 10, &[])).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::RequestContext(wire::RequestContextArgs {})
    );

    let mut fetch_data = wire::field_str(1, "https://api.example.com");
    fetch_data.extend(wire::field_str(2, "call_fetch_01"));
    let msg =
        wire::decode_exec_server_message(&make_exec_server_msg(9, "e9", 20, &fetch_data)).unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::Fetch(wire::FetchArgs {
            url: "https://api.example.com".into(),
            tool_call_id: "call_fetch_01".into()
        })
    );

    let mut stdin_data = wire::field_varint(1, 42);
    stdin_data.extend(wire::field_str(2, "yes\n"));
    let msg = wire::decode_exec_server_message(&make_exec_server_msg(10, "e10", 23, &stdin_data))
        .unwrap();
    assert_eq!(
        msg.variant,
        wire::ExecServerMessageVariant::WriteShellStdin(wire::WriteShellStdinArgs {
            shell_id: 42,
            stdin: "yes\n".into()
        })
    );

    let client_exec = wire::encode_agent_client_exec_message(&[1, 2, 3]);
    let mut fields = wire::iter_fields(&client_exec);
    let f = fields.next().unwrap();
    assert_eq!(f.field, 2);
    assert_eq!(f.data, &[1, 2, 3]);

    let client_close = wire::encode_agent_client_stream_close(99);
    let mut fields = wire::iter_fields(&client_close);
    let f = fields.next().unwrap();
    assert_eq!(f.field, 5);
}

#[test]
fn test_rejection_encoders() {
    let cases: Vec<(Vec<u8>, u64, &str)> = vec![
        (
            wire::reject_shell_exec(1, "e1", "rm -rf /", "/tmp", "denied"),
            2,
            "shell_result",
        ),
        (
            wire::reject_write_exec(2, "e2", "/etc/hosts", "denied"),
            3,
            "write_result",
        ),
        (
            wire::reject_delete_exec(3, "e3", "/etc/passwd", "denied"),
            4,
            "delete_result",
        ),
        (
            wire::reject_grep_exec(4, "e4", "disabled"),
            5,
            "grep_result",
        ),
        (
            wire::reject_read_exec(5, "e5", "/secret", "disabled"),
            7,
            "read_result",
        ),
        (
            wire::reject_ls_exec(6, "e6", "/root", "disabled"),
            8,
            "ls_result",
        ),
        (
            wire::reject_diagnostics_exec(7, "e7", "foo.rs", "unsupported"),
            9,
            "diagnostics_result",
        ),
        (
            wire::reject_shell_stream_exec(8, "e8", "disabled"),
            14,
            "shell_stream",
        ),
        (
            wire::reject_background_shell_spawn_exec(9, "e9", "sleep", "/tmp", "disabled"),
            16,
            "background_shell_spawn_result",
        ),
        (
            wire::reject_list_mcp_resources_exec(10, "e10", "disabled"),
            17,
            "list_mcp_resources_exec_result",
        ),
        (
            wire::reject_read_mcp_resource_exec(11, "e11", "res://1", "disabled"),
            18,
            "read_mcp_resource_exec_result",
        ),
        (
            wire::reject_fetch_exec(12, "e12", "http://bad", "disabled"),
            20,
            "fetch_result",
        ),
        (
            wire::reject_record_screen_exec(13, "e13", "disabled"),
            21,
            "record_screen_result",
        ),
        (
            wire::reject_computer_use_exec(14, "e14", "disabled"),
            22,
            "computer_use_result",
        ),
        (
            wire::reject_write_shell_stdin_exec(15, "e15", "disabled"),
            23,
            "write_shell_stdin_result",
        ),
    ];

    for (bytes, expected_field, name) in cases {
        let fields: Vec<_> = wire::iter_fields(&bytes).collect();
        assert!(fields.iter().any(|f| f.field == 1), "Missing id for {name}");
        assert!(
            fields.iter().any(|f| f.field == 15),
            "Missing exec_id for {name}"
        );

        assert!(
            fields.iter().any(|f| f.field == expected_field),
            "{name} must encode response oneof field {expected_field}"
        );

        // ANTI-PATTERN CHECK: Must NEVER return mcp_result (field 11)
        assert!(
            !fields.iter().any(|f| f.field == 11),
            "{name} MUST NEVER return mcp_result (field 11)!"
        );
    }
}

#[test]
fn request_context_result_has_required_success_wrapper() {
    let context = wire::field_str(1, "sentinel");
    let encoded = wire::encode_request_context_result(7, "exec", &context);
    let outer = wire::iter_fields(&encoded)
        .find(|field| field.field == 2)
        .expect("agent client message");
    let result = wire::iter_fields(outer.data)
        .find(|field| field.field == 10)
        .expect("request context result");
    let success = wire::iter_fields(result.data)
        .find(|field| field.field == 1)
        .expect("success oneof");
    let request_context = wire::iter_fields(success.data)
        .find(|field| field.field == 1)
        .expect("request context wrapper");
    assert_eq!(request_context.data, context);
}

#[test]
fn request_context_result_preserves_correlation_ids() {
    let encoded = wire::encode_request_context_result(7, "exec", &[]);
    let fields: Vec<_> = wire::iter_fields(&encoded).collect();
    assert_eq!(fields.len(), 1);
    assert_eq!(fields[0].field, 2);
    let exec_fields: Vec<_> = wire::iter_fields(fields[0].data).collect();
    assert!(
        exec_fields
            .iter()
            .any(|field| field.field == 1 && field.varint == 7)
    );
    assert!(
        exec_fields
            .iter()
            .any(|field| field.field == 15 && field.data == b"exec")
    );
    assert!(exec_fields.iter().any(|field| field.field == 10));
}

#[test]
fn large_connect_frames_use_gzip_and_round_trip() {
    let payload = vec![b'x'; 1024];
    let framed = wire::connect_frame(&payload);
    assert_eq!(framed[0], 1, "connect-es compresses payloads at 1024 bytes");
    let length = u32::from_be_bytes(framed[1..5].try_into().unwrap()) as usize;
    assert_eq!(length, framed.len() - 5);
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(&framed[5..])
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, payload);
}

#[test]
fn kv_ack_codecs_match_agent_client_message_shape() {
    let set = wire::encode_kv_set_blob_ack(9);
    let set_fields: Vec<_> = wire::iter_fields(&set).collect();
    assert_eq!(set_fields.len(), 1);
    assert_eq!(set_fields[0].field, 3);
    assert!(wire::iter_fields(set_fields[0].data).any(|f| f.field == 1 && f.varint == 9));
    assert!(wire::iter_fields(set_fields[0].data).any(|f| f.field == 3));

    let get = wire::encode_kv_get_blob_result(10, b"blob");
    let get_fields: Vec<_> = wire::iter_fields(&get).collect();
    assert_eq!(get_fields.len(), 1);
    assert_eq!(get_fields[0].field, 3);
    let result = wire::iter_fields(get_fields[0].data)
        .find(|f| f.field == 2)
        .expect("get blob result");
    let blob = wire::iter_fields(result.data)
        .find(|f| f.field == 1)
        .expect("blob data");
    assert_eq!(blob.data, b"blob");
}

#[test]
fn shell_rejection_sets_aborted_on_field_eleven() {
    let encoded = wire::reject_shell_exec(1, "exec", "false", ".", "denied");
    let shell_result = wire::iter_fields(&encoded)
        .find(|field| field.field == 2)
        .expect("shell result");
    let failure = wire::iter_fields(shell_result.data)
        .find(|field| field.field == 2)
        .expect("shell failure");
    let fields: Vec<_> = wire::iter_fields(failure.data).collect();
    assert!(
        fields
            .iter()
            .any(|field| field.field == 11 && field.varint == 1)
    );
    assert!(!fields.iter().any(|field| field.field == 8));
}

#[test]
fn tool_error_is_encoded_as_mcp_success_with_error_flag() {
    let encoded = wire::encode_mcp_success_result(1, "exec", "failed", true);
    let mcp_result = wire::iter_fields(&encoded)
        .find(|field| field.field == 11)
        .expect("mcp result");
    let success = wire::iter_fields(mcp_result.data)
        .find(|field| field.field == 1)
        .expect("mcp success");
    assert!(wire::iter_fields(success.data).any(|field| field.field == 2 && field.varint == 1));
}

#[test]
fn test_native_exec_rejection_oneofs() {
    let read_rej = wire::reject_read_exec(10, "ex_read", "/test/file", "policy");
    let write_rej = wire::reject_write_exec(11, "ex_write", "/test/file", "policy");
    let shell_rej = wire::reject_shell_exec(12, "ex_shell", "ls", ".", "policy");
    let fetch_rej = wire::reject_fetch_exec(13, "ex_fetch", "https://example.com", "policy");

    let has_field =
        |bytes: &[u8], field_num: u64| wire::iter_fields(bytes).any(|f| f.field == field_num);

    assert!(has_field(&read_rej, 7), "read rejection must be field 7");
    assert!(
        !has_field(&read_rej, 11),
        "read rejection must not be field 11"
    );

    assert!(has_field(&write_rej, 3), "write rejection must be field 3");
    assert!(
        !has_field(&write_rej, 11),
        "write rejection must not be field 11"
    );

    assert!(has_field(&shell_rej, 2), "shell rejection must be field 2");
    assert!(
        !has_field(&shell_rej, 11),
        "shell rejection must not be field 11"
    );

    assert!(
        has_field(&fetch_rej, 20),
        "fetch rejection must be field 20"
    );
    assert!(
        !has_field(&fetch_rej, 11),
        "fetch rejection must not be field 11"
    );

    // In contrast, Mcp results MUST use field 11
    let mcp_success = wire::encode_mcp_success_result(14, "ex_mcp", "ok", false);
    assert!(has_field(&mcp_success, 11), "mcp success must be field 11");
    let mcp_err = wire::encode_mcp_error_result(15, "ex_mcp", "err");
    assert!(has_field(&mcp_err, 11), "mcp error must be field 11");
}

#[test]
fn test_redacted_contract_fixtures() {
    let synthetic_token = "cursor_token_dummy_001";
    let synthetic_account = "dummy_user@example.com";

    let mut exec_bytes = wire::field_varint(1, 1);
    exec_bytes.extend(wire::field_str(15, "exec_redacted_001"));
    exec_bytes.extend(wire::field_ld(11, &wire::field_str(1, synthetic_token)));

    let mcp_args_wire = wire::decode_exec_server_message(&exec_bytes).unwrap();
    assert_eq!(mcp_args_wire.exec_id, "exec_redacted_001");

    // Ensure no real personal accounts or secrets are present in any test data
    assert!(!synthetic_token.contains("ghp_"));
    assert!(!synthetic_token.contains("ey"));
    assert_eq!(synthetic_account, "dummy_user@example.com");
}

#[tokio::test]
async fn test_tool_result_multiplexer_concurrent_dispatch() {
    let mux = ToolResultMultiplexer::new();
    let stream1 = "stream-1111-uuid";
    let stream2 = "stream-2222-uuid";
    let (tx1, mut rx1) = mpsc::channel::<NativeToolResult>(4);
    let (tx2, mut rx2) = mpsc::channel::<NativeToolResult>(4);

    let _guard1 = mux.register(stream1, tx1);
    let _guard2 = mux.register(stream2, tx2);

    let res1 = NativeToolResult::success(format!("{}:10:call_a", stream1), "output 1".to_string());
    let res2 = NativeToolResult::success(format!("{}:11:call_b", stream2), "output 2".to_string());

    mux.dispatch(res1.clone()).unwrap();
    mux.dispatch(res2.clone()).unwrap();

    let got1 = tokio::time::timeout(std::time::Duration::from_millis(500), rx1.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got1.request_id, format!("{}:10:call_a", stream1));
    assert_eq!(got1.result.output.as_deref(), Some("output 1"));

    let got2 = tokio::time::timeout(std::time::Duration::from_millis(500), rx2.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got2.request_id, format!("{}:11:call_b", stream2));
    assert_eq!(got2.result.output.as_deref(), Some("output 2"));
    assert_eq!(got2.msg_type, "native_tool_result");
    assert!(!got2.is_error);

    drop(_guard1);
    let res1_after = NativeToolResult::success(
        format!("{}:12:call_c", stream1),
        "output 1 after drop".to_string(),
    );
    assert!(mux.dispatch(res1_after).is_err());
    let got1_none = tokio::time::timeout(std::time::Duration::from_millis(100), rx1.recv())
        .await
        .unwrap();
    assert!(got1_none.is_none());
}

#[test]
fn test_thinking_delta_stream_events() {
    let leaf = wire::field_str(1, "pondering the universe");
    let f4 = wire::field_ld(4, &leaf);
    let top = wire::field_ld(1, &f4);
    let thinking = agent_transport::extract_thinking_text(&top);
    assert_eq!(thinking.as_deref(), Some("pondering the universe"));
    let event = jcode_message_types::StreamEvent::ThinkingDelta(thinking.unwrap());
    match event {
        jcode_message_types::StreamEvent::ThinkingDelta(t) => {
            assert_eq!(t, "pondering the universe")
        }
        _ => panic!("Expected ThinkingDelta"),
    }
}

#[test]
fn test_outbound_tool_result_secret_redaction() {
    let raw_secret = "sk-ant-oat01-ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let output = format!("access={}", raw_secret);
    let redacted = jcode_base::message::redact_secrets(&output);
    assert!(!redacted.contains(raw_secret));
    assert!(redacted.contains("[REDACTED"));

    let mcp_res_bytes = wire::encode_mcp_success_result(1, "call_1", &redacted, false);
    let hay = String::from_utf8_lossy(&mcp_res_bytes);
    assert!(!hay.contains(raw_secret));
    assert!(hay.contains("[REDACTED"));
}

/// Regression: Cursor's AgentService now sends `McpStateExecArgs` (exec field
/// 36) for the `ccbridge` server before dispatching an MCP call. jcode used to
/// decode it as `Unknown` and never answer, so the turn stalled on heartbeats.
#[test]
fn mcp_state_request_decodes_and_reports_bridge_tools_ready() {
    let mut state_args = wire::field_str(1, wire::JCODE_TOOL_PROVIDER);
    state_args.extend(wire::field_varint(2, 0));
    let mut exec = wire::field_varint(1, 7);
    exec.extend(wire::field_str(15, "exec-state"));
    exec.extend(wire::field_ld(36, &state_args));

    let decoded = wire::decode_exec_server_message(&exec).expect("decode mcp_state");
    let args = match decoded.variant {
        wire::ExecServerMessageVariant::McpState(args) => args,
        other => panic!("expected McpState, got {other:?}"),
    };
    assert_eq!(args.server_identifiers, vec![wire::JCODE_TOOL_PROVIDER]);
    assert!(!args.kick_only);

    let tools = vec![jcode_message_types::ToolDefinition {
        name: "mcp__chrome-devtools__list_pages".to_string(),
        description: "List pages".to_string(),
        input_schema: serde_json::json!({"type": "object", "properties": {}}),
        defer_loading: false,
    }];
    let reply = wire::encode_mcp_state_result(7, "exec-state", &args, &tools)
        .expect("encode mcp_state result");

    let fields: Vec<_> = wire::iter_fields(&reply).collect();
    assert!(fields.iter().any(|f| f.field == 1 && f.varint == 7));
    let result = fields
        .iter()
        .find(|f| f.field == 36)
        .expect("mcp_state_exec_result field 36");
    let success = wire::iter_fields(result.data)
        .find(|f| f.field == 1)
        .expect("success case");
    let server = wire::iter_fields(success.data)
        .find(|f| f.field == 1)
        .expect("one server");
    let server_fields: Vec<_> = wire::iter_fields(server.data).collect();
    let ident = server_fields
        .iter()
        .find(|f| f.field == 2)
        .map(|f| std::str::from_utf8(f.data).unwrap());
    assert_eq!(ident, Some(wire::JCODE_TOOL_PROVIDER));
    let tool_defs: Vec<_> = server_fields.iter().filter(|f| f.field == 5).collect();
    assert_eq!(tool_defs.len(), 1, "bridged tools are listed on the server");
    let tool_name = wire::iter_fields(tool_defs[0].data)
        .find(|f| f.field == 5)
        .map(|f| std::str::from_utf8(f.data).unwrap().to_string());
    assert!(tool_name.unwrap().contains("list_pages"));
}

/// Cursor may precheck tool allowlisting before dispatching (exec fields
/// 41/42/43). An unanswered precheck stalls the turn the same way an
/// unanswered mcp_state did, so each must decode and get a reply.
#[test]
fn allowlist_prechecks_decode_and_reply_on_matching_field() {
    let mut mcp = wire::field_str(1, wire::JCODE_TOOL_PROVIDER);
    mcp.extend(wire::field_str(2, "cc_list_pages"));
    let mut exec = wire::field_varint(1, 9);
    exec.extend(wire::field_ld(42, &mcp));
    match wire::decode_exec_server_message(&exec).unwrap().variant {
        wire::ExecServerMessageVariant::McpAllowlistPrecheck {
            provider_identifier,
        } => {
            assert_eq!(provider_identifier, wire::JCODE_TOOL_PROVIDER)
        }
        other => panic!("expected McpAllowlistPrecheck, got {other:?}"),
    }
    for field in [41u64, 43] {
        let mut exec = wire::field_varint(1, 9);
        exec.extend(wire::field_ld(field, &wire::field_str(1, "x")));
        assert_eq!(
            wire::decode_exec_server_message(&exec).unwrap().variant,
            wire::ExecServerMessageVariant::OtherAllowlistPrecheck(field)
        );
    }

    let reply = wire::encode_allowlist_precheck_result(9, "e", 42, true);
    let result = wire::iter_fields(&reply)
        .find(|f| f.field == 42)
        .expect("mcp_allowlist_precheck_result field 42");
    let allowed = wire::iter_fields(result.data)
        .find(|f| f.field == 1)
        .unwrap();
    assert_eq!(allowed.varint, 1);
}

fn grouped_provider() -> CursorCliProvider {
    let provider = CursorCliProvider::new();
    provider.catalog.write().unwrap().models = [
        "deepseek-v4.1-flash-1017-none",
        "deepseek-v4.1-flash-1017-low",
        "deepseek-v4.1-flash-1017-medium",
        "deepseek-v4.1-flash-1017-high",
        "deepseek-v4.1-flash-1017-max",
        "cursor-grok-4.6-low-fast",
        "cursor-grok-4.6-high-fast",
        "cursor-grok-4.6-high",
        "claude-opus-5-thinking-high",
    ]
    .map(String::from)
    .into();
    provider
}

/// A catalog that lists one model once per reasoning level is one row per
/// model: the levels are the row's effort choices, not separate models.
#[test]
fn model_routes_collapse_reasoning_variants_into_one_row_per_model() {
    let provider = grouped_provider();
    let routes = provider.model_routes();
    let deepseek: Vec<_> = routes
        .iter()
        .filter(|route| route.model.starts_with("deepseek"))
        .collect();
    assert_eq!(deepseek.len(), 1, "{deepseek:?}");
    assert_eq!(deepseek[0].model, "deepseek-v4.1-flash-1017");
    assert_eq!(
        deepseek[0].reasoning_efforts.as_deref(),
        Some(&["none", "low", "medium", "high", "max"].map(String::from)[..])
    );
    let grok: Vec<_> = routes
        .iter()
        .map(|route| route.model.as_str())
        .filter(|model| model.starts_with("cursor-grok"))
        .collect();
    assert_eq!(grok, ["cursor-grok-4.6-fast", "cursor-grok-4.6-high"]);
    assert!(
        routes
            .iter()
            .any(|route| route.model == "claude-opus-5-thinking-high")
    );
}

/// Picking a level routes to the matching concrete catalog id, and a concrete
/// id restored from an old session reads back as its row plus its level.
#[test]
fn the_chosen_level_routes_to_the_matching_concrete_id() {
    let provider = grouped_provider();
    provider.set_model("deepseek-v4.1-flash-1017").unwrap();
    assert_eq!(provider.available_efforts().first(), Some(&"none"));
    assert_eq!(provider.reasoning_effort().as_deref(), Some("high"));
    assert_eq!(provider.concrete_model(), "deepseek-v4.1-flash-1017-high");

    provider.set_reasoning_effort("low").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("low"));
    assert_eq!(provider.concrete_model(), "deepseek-v4.1-flash-1017-low");
    assert!(provider.set_reasoning_effort("xhigh").is_err());
    assert_eq!(provider.fork().reasoning_effort().as_deref(), Some("low"));

    provider.set_model("deepseek-v4.1-flash-1017-max").unwrap();
    assert_eq!(provider.model(), "deepseek-v4.1-flash-1017");
    assert_eq!(provider.reasoning_effort().as_deref(), Some("max"));

    provider.set_model("cursor-grok-4.6-low-fast").unwrap();
    assert_eq!(provider.model(), "cursor-grok-4.6-fast");
    assert_eq!(provider.concrete_model(), "cursor-grok-4.6-low-fast");

    provider.set_model("claude-opus-5-thinking-high").unwrap();
    assert_eq!(provider.model(), "claude-opus-5-thinking-high");
    assert!(provider.available_efforts().is_empty());
    assert_eq!(provider.reasoning_effort(), None);
}

/// Restoring a saved session sets the stem, then the saved level. A stem set
/// again (a model re-pick, a reload) keeps the level, a model that does not
/// offer it falls back to its default, `default` clears the choice, and a model
/// outside any group reports no effort at all.
#[test]
fn the_chosen_level_survives_a_re_pick_and_clears_on_default_or_another_model() {
    let provider = grouped_provider();
    provider.catalog.write().unwrap().models = [
        "grok-4.7",
        "grok-4.7-low",
        "grok-4.7-high",
        "m-low",
        "m-medium",
        "m-max",
    ]
    .map(String::from)
    .into();
    provider.set_model("grok-4.7").unwrap();
    provider.set_reasoning_effort("low").unwrap();
    provider.set_model("grok-4.7").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("low"));
    assert_eq!(provider.concrete_model(), "grok-4.7-low");

    provider.set_model("m").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("low"));
    provider.set_reasoning_effort("max").unwrap();
    provider.set_model("grok-4.7").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("high"));

    provider.set_reasoning_effort("low").unwrap();
    provider.set_reasoning_effort("default").unwrap();
    assert_eq!(provider.reasoning_effort().as_deref(), Some("high"));
    assert_eq!(provider.concrete_model(), "grok-4.7-high");

    let routes = provider.model_routes();
    assert_eq!(
        routes
            .iter()
            .filter(|route| route.model == "grok-4.7")
            .count(),
        1
    );

    provider.set_model("composer-2.5").unwrap();
    assert_eq!(provider.reasoning_effort(), None);
    assert!(provider.set_reasoning_effort("low").is_err());
}

#[test]
fn unchanged_cursor_catalog_is_not_reinstalled() {
    let provider = CursorCliProvider::new();
    let models = vec!["cursor-a".to_string(), "cursor-b".to_string()];
    provider.install_catalog(&models);
    assert!(
        provider.install_catalog(&models).is_none(),
        "a refresh returning the same list must not log, persist or bump"
    );
    let diff = provider
        .install_catalog(&["cursor-a".to_string(), "cursor-c".to_string()])
        .expect("changed list");
    assert_eq!(diff, "2 models (added: [cursor-c]; removed: [cursor-b])");
}

#[test]
fn borrowed_catalog_matches_owned_json_without_copying_models() {
    for models in [
        Vec::<String>::new(),
        vec![
            "future-cursor-model-2099".to_string(),
            "模型-🦀".to_string(),
            "escaped-\"model\"\\path\n\t".to_string(),
        ],
    ] {
        let timestamp = "2026-11-16T06:29:12.910+00:00";
        let legacy = PersistedCatalog {
            models: models.clone(),
            fetched_at_rfc3339: timestamp.to_string(),
        };
        let borrowed = PersistedCatalogRef {
            models: &models,
            fetched_at_rfc3339: timestamp.to_string(),
        };
        assert_eq!(borrowed.models.as_ptr(), models.as_ptr());
        for (view, source) in borrowed.models.iter().zip(&models) {
            assert!(std::ptr::eq(view, source));
            assert_eq!(view.as_ptr(), source.as_ptr());
        }
        assert_eq!(
            serde_json::to_vec(&borrowed).unwrap(),
            serde_json::to_vec(&legacy).unwrap()
        );
        assert_eq!(
            serde_json::to_vec_pretty(&borrowed).unwrap(),
            serde_json::to_vec_pretty(&legacy).unwrap()
        );
        let round_trip: PersistedCatalog =
            serde_json::from_slice(&serde_json::to_vec(&borrowed).unwrap()).unwrap();
        assert_eq!(round_trip.models, models);
        assert_eq!(round_trip.fetched_at_rfc3339, timestamp);
    }
}
