use super::*;
use crate::modsync::test_support::{MockResponse, MockServer};
use serde_json::json;

#[tokio::test]
async fn local_search_and_detail_mock_keep_cf_protocol() {
    let server = MockServer::start(vec![
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!({"data":[{"id":42,"name":"Iron Chests","slug":"iron-chests","latestFilesIndexes":[]}]})).unwrap() },
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!({"data":{"id":42,"name":"Iron Chests","slug":"iron-chests","logo":{"thumbnailUrl":"thumb"}}})).unwrap() },
        MockResponse { status: 200, content_type: "application/json", body: serde_json::to_vec(&json!({"data":{"fileId":1001,"fileName":"iron.jar","downloadUrl":"https://edge.forgecdn.net/files/1/1/iron.jar","fileLength":5,"dependencies":[],"hashes":[{"algo":"1","value":"sha"}]}})).unwrap() },
    ]);
    let client = CurseForgeClient::with_base_url(&server.url);
    let hits = client
        .search_by_loader("iron chests", "1.20.1", "fabric")
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    let first = server.next_request();
    assert!(first.starts_with("GET /mods/search?gameId=432&classId=6&sortField=2&sortOrder=desc&pageSize=8&modLoaderType=4&gameVersion=1.20.1&searchFilter=iron%20chests "));
    assert!(first.to_ascii_lowercase().contains("user-agent: voxlink/"));
    assert_eq!(
        client.mod_detail(42).await.unwrap().unwrap()["name"],
        "Iron Chests"
    );
    assert_eq!(
        client.file_detail(42, 1001).await.unwrap().unwrap()["fileLength"],
        5
    );
    assert!(server.next_request().starts_with("GET /mods/42 "));
    assert!(server
        .next_request()
        .starts_with("GET /mods/42/files/1001 "));
    assert!(client.search("   ", "", 0).await.unwrap().is_empty());
}

#[test]
fn loader_cdn_and_file_pick_match_go() {
    assert_eq!(cf_loader_type("Forge"), 1);
    assert_eq!(cf_loader_type("fabric"), 4);
    assert_eq!(cf_loader_type("NEOFORGE"), 6);
    assert_eq!(cf_loader_type("quilt"), 0);
    assert_eq!(
        cf_cdn_url(123456, "a b.jar"),
        "https://edge.forgecdn.net/files/123/456/a b.jar"
    );
    let mod_object = json!({"latestFilesIndexes":[
        {"gameVersion":"1.20.1","modLoader":"4","fileId":"9","releaseType":"1"},
        {"gameVersion":"1.21","modLoader":"4","fileId":"8","releaseType":"0"},
        {"gameVersion":"1.20.1","modLoader":"1","fileId":"7","releaseType":"0"},
        {"gameVersion":"1.20.1","modLoader":"4","fileId":"6","releaseType":"0"}
    ]});
    assert_eq!(
        jstr(
            cf_pick_file_index(Some(&mod_object), "1.20.1", "fabric").unwrap(),
            "fileId"
        ),
        "6"
    );
    assert!(cf_pick_file_index(Some(&mod_object), "9.9", "fabric").is_none());
}

#[test]
fn dependencies_hash_and_icon_match_go() {
    let file = json!({"dependencies":[
        {"relationType":"3","modId":3061,"fileId":4528},
        {"relationType":"2","modId":1,"fileId":2},
        {"relationType":"3","modId":0,"fileId":5},
        {"relationType":"3","modId":"x","fileId":"y"}
    ]});
    assert_eq!(cf_dep_ids_of(&file), ["3061:4528"]);
    let mut entry = ModSyncEntry::new();
    entry.sha512 = "clear".into();
    cf_fill_hash(
        &mut entry,
        &json!({"hashes":[{"algo":"1","value":"cfsha1"}]}),
    );
    assert_eq!(entry.sha1, "cfsha1");
    assert!(entry.sha512.is_empty());
    assert_eq!(
        cf_icon_url(&json!({"logo":{"thumbnailUrl":"thumb","url":"full"}})),
        "thumb"
    );
    assert_eq!(cf_icon_url(&json!({"logo":{"url":"full"}})), "full");
    assert_eq!(cf_map_from_ids(1, "a.jar", 2)["fileLength"], 2);
}
