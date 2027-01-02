use super::*;

#[test]
fn render_cloud_sessions_dashboard_html_escapes_and_lists_rows() {
    let items: Vec<CloudSessionListItem> = serde_json::from_str(
        r#"[
          {"session_id":"session_x","title":"Hello <b> & \"world\"","message_count":12,"uploaded_at":"2026-05-29T00:00:00Z"},
          {"session_id":"session_y","short_name":"shorty","message_count":"3","uploaded_at":"2026-05-28T00:00:00Z"}
        ]"#,
    )
    .expect("parse items");

    let html =
        render_cloud_sessions_dashboard_html("alice", &items, &std::collections::BTreeMap::new());
    assert!(html.contains("Jade Cloud Sessions"));
    assert!(html.contains("user: alice"));
    assert!(html.contains("2 session(s)"));
    assert!(html.contains("session_x"));
    assert!(html.contains("shorty"));
    // Raw title must be escaped (no live markup, quotes escaped).
    assert!(!html.contains("Hello <b>"));
    assert!(html.contains("Hello &lt;b&gt; &amp; &quot;world&quot;"));
    assert!(html.contains(">12<"));
    assert!(html.contains(">3<"));
}

#[test]
fn render_cloud_sessions_dashboard_html_handles_empty() {
    let html = render_cloud_sessions_dashboard_html("dev", &[], &std::collections::BTreeMap::new());
    assert!(html.contains("0 session(s)"));
    assert!(html.contains("No uploaded sessions found."));
}

#[test]
fn render_cloud_sessions_dashboard_html_links_rows_with_view_files() {
    let items: Vec<CloudSessionListItem> = serde_json::from_str(
        r#"[
          {"session_id":"session_x","title":"X","message_count":1,"uploaded_at":"2026-05-29T00:00:00Z"},
          {"session_id":"session_y","title":"Y","message_count":2,"uploaded_at":"2026-05-28T00:00:00Z"}
        ]"#,
    )
    .expect("parse items");
    let mut links = std::collections::BTreeMap::new();
    links.insert(
        "session_x".to_string(),
        "dash-views/session_x.html".to_string(),
    );

    let html = render_cloud_sessions_dashboard_html("alice", &items, &links);
    assert!(html.contains("<a href='dash-views/session_x.html'>session_x</a>"));
    assert!(html.contains("<td class='id'>session_y</td>"));
}

#[test]
fn sanitize_filename_keeps_safe_chars_and_replaces_others() {
    assert_eq!(
        sanitize_filename("session_abc-123.json"),
        "session_abc-123.json"
    );
    assert_eq!(sanitize_filename("a/b c:d"), "a_b_c_d");
}

#[test]
fn dashboard_views_dir_is_sibling_of_dashboard() {
    let dir = dashboard_views_dir(std::path::Path::new("/tmp/out/dash.html"));
    assert_eq!(dir, std::path::PathBuf::from("/tmp/out/dash-views"));
}

#[test]
fn relative_link_is_relative_to_dashboard_parent() {
    let link = relative_link(
        std::path::Path::new("/tmp/out/dash.html"),
        std::path::Path::new("/tmp/out/dash-views/session_x.html"),
    );
    assert_eq!(link.as_deref(), Some("dash-views/session_x.html"));
}

#[test]
fn parse_cloud_session_list_json_accepts_array_and_object_wrappers() {
    // Real helper shape: a top-level array.
    let array = parse_cloud_session_list_json(
        r#"[{"session_id":"session_a","message_count":2,"uploaded_at":"2026-05-29T00:00:00Z"}]"#,
    )
    .expect("parse array");
    assert_eq!(array.len(), 1);
    assert_eq!(array[0].session_id.as_deref(), Some("session_a"));

    let items = parse_cloud_session_list_json(r#"{"items":[{"session_id":"session_b"}]}"#)
        .expect("parse items wrapper");
    assert_eq!(items[0].session_id.as_deref(), Some("session_b"));

    let sessions = parse_cloud_session_list_json(r#"{"sessions":[{"session_id":"session_c"}]}"#)
        .expect("parse sessions wrapper");
    assert_eq!(sessions[0].session_id.as_deref(), Some("session_c"));

    assert!(
        parse_cloud_session_list_json("[]")
            .expect("parse empty")
            .is_empty()
    );
}

#[test]
fn parse_cloud_session_list_json_rejects_unexpected_shapes() {
    let err = parse_cloud_session_list_json(r#"{"unexpected":true}"#)
        .expect_err("object without items/sessions");
    assert!(err.to_string().contains("items"));

    let err = parse_cloud_session_list_json("42").expect_err("scalar");
    assert!(err.to_string().contains("a number"));
}
