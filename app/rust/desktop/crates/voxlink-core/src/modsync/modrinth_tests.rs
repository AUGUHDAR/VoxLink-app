use super::*;
use crate::modsync::test_support::{MockResponse, MockServer};
use serde_json::json;

#[tokio::test]
async fn local_version_files_and_projects_chunks_preserve_partial_results() {
    let server = MockServer::start(vec![
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: br#"{"hash":{"project_id":"P","version_number":"1"}}"#.to_vec(),
        },
        MockResponse {
            status: 200,
            content_type: "application/json",
            body: br#"[{"id":"P","title":"Project"}]"#.to_vec(),
        },
    ]);
    let client = ModrinthClient::with_api_urls(vec![server.url.clone()]);
    let versions = client.versions_from_sha1(&["hash".into()]).await;
    assert_eq!(versions["hash"]["project_id"], "P");
    let request = server.next_request();
    assert!(request.contains("POST /version_files HTTP/1.1"));
    assert!(request.contains(r#""algorithm":"sha1""#));
    let projects = client.projects_by_ids(&["P".into()]).await;
    assert_eq!(projects["P"]["title"], "Project");
    assert!(server
        .next_request()
        .contains("GET /projects?ids=%5B%22P%22%5D HTTP/1.1"));
}

#[tokio::test]
async fn local_source_failover_and_not_found_match_go() {
    let mirror = MockServer::start(vec![MockResponse {
        status: 404,
        content_type: "text/plain",
        body: b"missing".to_vec(),
    }]);
    let official = MockServer::start(vec![MockResponse {
        status: 200,
        content_type: "application/json",
        body: br#"{"id":"P","slug":"p"}"#.to_vec(),
    }]);
    let client = ModrinthClient::with_api_urls(vec![mirror.url.clone(), official.url.clone()]);
    assert_eq!(client.project("P").await.unwrap().unwrap()["slug"], "p");
    assert!(mirror.next_request().starts_with("GET /project/P "));
    assert!(official.next_request().starts_with("GET /project/P "));

    let missing = MockServer::start(vec![MockResponse {
        status: 404,
        content_type: "text/plain",
        body: b"missing".to_vec(),
    }]);
    let client = ModrinthClient::with_api_urls(vec![missing.url.clone()]);
    assert!(client.project("P").await.unwrap().is_none());
    assert!(missing.next_request().starts_with("GET /project/P "));
}

#[test]
fn distinct_project_ids_keep_first_seen_order() {
    let values = vec![
        json!({"project_id":"B"}),
        json!({"project_id":"A"}),
        json!({"project_id":"B"}),
        json!({}),
    ];
    assert_eq!(modrinth_distinct_project_ids(&values), ["B", "A"]);
}

#[test]
fn mirror_mapping_matches_go() {
    for (input, want) in [
        (
            "https://cdn.modrinth.com/data/P/versions/V/a.jar",
            "https://mod.mcimirror.top/data/P/versions/V/a.jar",
        ),
        (
            "https://edge.forgecdn.net/files/123/456/mod.jar",
            "https://mod.mcimirror.top/files/123/456/mod.jar",
        ),
        (
            "https://mediafilez.forgecdn.net/files/1/2/mod.jar?token=x",
            "https://mod.mcimirror.top/files/1/2/mod.jar?token=x",
        ),
        (
            "https://media.forgecdn.net/files/9/9/m.jar",
            "https://mod.mcimirror.top/files/9/9/m.jar",
        ),
        (
            "https://x-service.overwolf.wtf/files/a.jar",
            "https://mod.mcimirror.top/files/a.jar",
        ),
        ("https://example.com/a.jar", "https://example.com/a.jar"),
        ("", ""),
    ] {
        assert_eq!(modrinth_mirror_download_url(input), want);
    }
    assert_eq!(
        modrinth_api_urls("/version_files"),
        [
            format!("{MODRINTH_MIRROR_API}/version_files"),
            format!("{MODRINTH_API}/version_files")
        ]
    );
}

#[test]
fn safe_file_names_match_go() {
    for bad in [
        "",
        "  ",
        "../a.jar",
        "a/b.jar",
        "a\\b.jar",
        "c:a.jar",
        "a\u{1}b.jar",
        "a\u{7f}b.jar",
    ] {
        assert!(modrinth_ensure_safe_file_name(bad).is_err(), "{bad:?}");
    }
    for good in ["a.jar", "Mod 1.2 [x].jar", "a-b_c.jar"] {
        assert!(modrinth_ensure_safe_file_name(good).is_ok(), "{good:?}");
    }
    let temp = crate::modsync::TempDir::new().unwrap();
    assert!(modsync_safe_file_name("ok.jar", temp.path()));
    assert!(!modsync_safe_file_name("..\\evil.jar", temp.path()));
}

#[test]
fn retry_escape_server_only_and_hashes_match_go() {
    assert_eq!(parse_retry_after(None), 3);
    assert_eq!(parse_retry_after(Some(" 7 ")), 7);
    assert_eq!(parse_retry_after(Some("wed, 21 Oct")), 3);
    assert_eq!(modrinth_escape("a\"b\\c"), "a\\\"b\\\\c");
    assert!(modrinth_is_server_only(Some(
        &json!({"client_side":"unsupported"})
    )));
    assert!(!modrinth_is_server_only(Some(
        &json!({"client_side":"required","environment":["server_only"]})
    )));
    assert!(!modrinth_is_server_only(Some(
        &json!({"client_side":"optional"})
    )));
    assert!(modrinth_is_server_only(Some(
        &json!({"environment":["server_only"]})
    )));
    assert_eq!(
        file_hashes(&json!({"hashes":{"sha1":"one","sha512":"two"}})),
        ("one".into(), "two".into())
    );
}
