use super::*;
use serde_json::{json, Value};

#[test]
fn wire_field_names_and_order_match_go() {
    let entry = ModSyncEntry {
        project_id: "P1".into(),
        slug: "sodium".into(),
        title: "Sodium".into(),
        version_number: "0.5.3".into(),
        file_name: "sodium-fabric-mc1.20.1-0.5.3.jar".into(),
        download_url: "https://cdn.modrinth.com/data/P1/sodium.jar".into(),
        sha1: "a".repeat(40),
        sha512: "bb".into(),
        icon_url: "https://cdn.modrinth.com/icon.png".into(),
        size: 1_024_000,
        loaders: vec!["fabric".into()],
        game_versions: vec!["1.20.1".into()],
        source_kind: String::new(),
    };
    let want = concat!(
        r#"{"projectId":"P1","slug":"sodium","title":"Sodium","versionNumber":"0.5.3","#,
        r#""fileName":"sodium-fabric-mc1.20.1-0.5.3.jar","url":"https://cdn.modrinth.com/data/P1/sodium.jar","#,
        r#""sha1":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","sha512":"bb","#,
        r#""iconUrl":"https://cdn.modrinth.com/icon.png","size":1024000,"loaders":["fabric"],"gameVersions":["1.20.1"]}"#,
    );
    assert_eq!(serde_json::to_string(&entry).unwrap(), want);
    let map = entry.to_map();
    let mut keys: Vec<_> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "fileName",
            "gameVersions",
            "iconUrl",
            "loaders",
            "projectId",
            "sha1",
            "sha512",
            "size",
            "slug",
            "title",
            "url",
            "versionNumber",
        ]
    );
    for forbidden in [
        "foundOn",
        "depProjectIds",
        "cfDepIds",
        "downloadUrl",
        "DownloadURL",
    ] {
        assert!(!serde_json::to_string(&entry).unwrap().contains(forbidden));
    }
}

#[test]
fn empty_and_missing_lists_serialize_as_arrays() {
    assert_eq!(
        serde_json::to_string(&ModSyncEntry::new()).unwrap(),
        concat!(
            r#"{"projectId":"","slug":"","title":"","versionNumber":"","fileName":"","url":"","#,
            r#""sha1":"","sha512":"","iconUrl":"","size":0,"loaders":[],"gameVersions":[]}"#,
        )
    );
    let entry = ModSyncEntry::from_wire(&json!({"loaders": null, "gameVersions": null}));
    assert_eq!(entry.loaders, Vec::<String>::new());
    assert_eq!(entry.game_versions, Vec::<String>::new());
    assert!(serde_json::to_string(&entry)
        .unwrap()
        .contains(r#""loaders":[]"#));
}

#[test]
fn guess_title_matches_go_cases() {
    for (input, want) in [
        ("sodium-fabric-mc1.20.1-0.5.3.jar", "sodium"),
        ("memoryleakfix-1.19-1.20-1.1.5.jar", "memoryleakfix"),
        ("Iron-Chests-Mod-1.20.1.jar", "Iron Chests Mod"),
        ("jei-1.20.1-forge-12.0.0.19.jar", "jei"),
        ("some_mod_2.0_fabric.jar", "some mod"),
        ("plainname.jar", "plainname"),
        ("", ""),
        (".jar", ".jar"),
        ("UPPER-NEOFORGE.JAR.DISABLED", "UPPER"),
        ("sodium-fabric.jar.part", "sodium"),
    ] {
        assert_eq!(guess_title_from_file_name(input), want, "input={input}");
    }
}

#[test]
fn entry_from_file_name_keeps_filename_and_fallback() {
    let entry = ModSyncEntry::from_file_name("Unknown-Mod-1.2.jar");
    assert_eq!(entry.file_name, "Unknown-Mod-1.2.jar");
    assert_eq!(entry.title, "Unknown Mod");
    assert_eq!(ModSyncEntry::from_file_name("x.jar").title, "x");
    assert_eq!(ModSyncEntry::from_file_name("").title, "");
    assert_eq!(ModSyncEntry::from_file_name(".jar").title, ".jar");
}

#[test]
fn from_version_uses_primary_and_merges_project() {
    let version = version_fixture();
    let project = json!({"slug":"slug1","title":"Title1","icon_url":"icon"});
    let entry = ModSyncEntry::from_version(Some(&version), Some(&project));
    assert_eq!(entry.project_id, "P1");
    assert_eq!(entry.version_number, "1.0");
    assert_eq!(entry.loaders, ["fabric"]);
    assert_eq!(entry.game_versions, ["1.20.1"]);
    assert_eq!(entry.file_name, "b.jar");
    assert_eq!(entry.download_url, "https://cdn.modrinth.com/b.jar");
    assert_eq!(entry.size, 20);
    assert_eq!(entry.sha1, "s1");
    assert_eq!(entry.sha512, "s2");
    assert_eq!(
        (
            entry.slug.as_str(),
            entry.title.as_str(),
            entry.icon_url.as_str()
        ),
        ("slug1", "Title1", "icon")
    );
}

#[test]
fn from_version_handles_nil_primary_fallback_and_title_guessing() {
    assert_eq!(
        ModSyncEntry::from_version(None, Some(&json!({"title":"X"}))),
        ModSyncEntry::new()
    );

    let no_primary = json!({
        "project_id":"P", "files":[null, {"filename":"first.jar"}, {"filename":"second.jar"}]
    });
    let entry = ModSyncEntry::from_version(Some(&no_primary), None);
    assert_eq!(entry.file_name, "first.jar");
    assert_eq!(entry.title, "first");

    let mut no_file_name = no_primary.clone();
    no_file_name["files"] = json!([{"primary":true}]);
    let entry = ModSyncEntry::from_version(Some(&no_file_name), Some(&json!({"slug":"slug"})));
    assert_eq!(entry.title, "slug");
    let entry = ModSyncEntry::from_version(Some(&no_file_name), None);
    assert_eq!(entry.title, "P");

    let mut no_file = no_primary;
    no_file_name["files"] = json!([]);
    no_file["files"] = json!([]);
    let entry = ModSyncEntry::from_version(Some(&no_file), Some(&json!({"title":"   "})));
    assert_eq!(entry.title, "P");
}

#[test]
fn from_meta_and_version_matches_fallbacks() {
    let meta = json!({"id":"ID","slug":"s","title":"T","icon_url":"i"});
    let meta_only = ModSyncEntry::from_meta_and_version(Some(&meta), None);
    assert_eq!(meta_only.project_id, "ID");
    assert_eq!(meta_only.title, "T");
    assert_eq!(meta_only.loaders, Vec::<String>::new());
    assert_eq!(
        ModSyncEntry::from_meta_and_version(None, Some(&version_fixture())),
        ModSyncEntry::new()
    );

    let with_primary_id = json!({"project_id":"preferred","id":"other"});
    assert_eq!(
        ModSyncEntry::from_meta_and_version(Some(&with_primary_id), None).project_id,
        "preferred"
    );
    let entry = ModSyncEntry::from_meta_and_version(Some(&meta), Some(&version_fixture()));
    assert_eq!(entry.file_name, "b.jar");
    assert_eq!(entry.size, 20);
}

#[test]
fn from_wire_reads_all_fields_and_title_fallbacks() {
    let wire = json!({
        "projectId":"P", "slug":"S", "title":"Title", "versionNumber":"V",
        "fileName":"f.jar", "url":"u", "sha1":"h1", "sha512":"h2", "iconUrl":"i",
        "size":"123", "loaders":["fabric", 1, null, "forge"],
        "gameVersions":["1.20.1", false, "1.21"]
    });
    let entry = ModSyncEntry::from_wire(&wire);
    assert_eq!(entry.project_id, "P");
    assert_eq!(entry.slug, "S");
    assert_eq!(entry.title, "Title");
    assert_eq!(entry.version_number, "V");
    assert_eq!(entry.file_name, "f.jar");
    assert_eq!(entry.download_url, "u");
    assert_eq!(entry.sha1, "h1");
    assert_eq!(entry.sha512, "h2");
    assert_eq!(entry.icon_url, "i");
    assert_eq!(entry.size, 123);
    assert_eq!(entry.loaders, ["fabric", "forge"]);
    assert_eq!(entry.game_versions, ["1.20.1", "1.21"]);
    assert_eq!(
        ModSyncEntry::from_wire(&json!({"projectId":"P","slug":"S"})).title,
        "S"
    );
    assert_eq!(
        ModSyncEntry::from_wire(&json!({"projectId":"P","title":"  "})).title,
        "P"
    );
    assert_eq!(
        ModSyncEntry::from_wire(&json!({"projectId":"P","slug":"S","title":" T "})).title,
        " T "
    );
}

#[test]
fn entries_from_wire_skips_non_objects_and_keeps_order() {
    let entries = ModSyncEntry::entries_from_wire(&[
        json!(null),
        json!(1),
        json!({"projectId":"A"}),
        json!([]),
        json!({"projectId":"B"}),
    ]);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.project_id.as_str())
            .collect::<Vec<_>>(),
        ["A", "B"]
    );
    assert!(ModSyncEntry::entries_from_wire(&[]).is_empty());
}

#[test]
fn gson_accessors_match_go_zero_values_and_coercions() {
    let object = json!({
        "text":"hello", "number":12, "float":1.25, "bool":true, "null":null,
        "array":["x", 2, null, false, "y"], "object":{"a":1},
        "hashes":{"sha1":"one", "sha512":2}, "bad_hashes":[]
    });
    assert_eq!(jstr(&object, "missing"), "");
    assert_eq!(jstr(&object, "null"), "");
    assert_eq!(jstr(&object, "text"), "hello");
    assert_eq!(jstr(&object, "number"), "12");
    assert_eq!(jstr(&object, "float"), "1.25");
    assert_eq!(jstr(&object, "bool"), "true");
    assert_eq!(jstr(&object, "array"), "");
    assert_eq!(jstr(&object, "object"), "");
    assert_eq!(jstr(&json!({"n":1e-7}), "n"), "0.0000001");
    assert_eq!(jstr(&json!({"n":1e20}), "n"), "100000000000000000000");
    assert_eq!(jstr_list(&object, "array"), ["x", "y"]);
    assert!(jstr_list(&object, "missing").is_empty());
    assert!(jstr_list(&object, "object").is_empty());
    assert!(jbool(&object, "bool"));
    assert!(!jbool(&object, "missing"));
    assert!(!jbool(&json!({"v":"true"}), "v"));
    assert_eq!(jnum64(&object, "number"), 12);
    assert_eq!(jnum64(&object, "float"), 1);
    assert_eq!(jnum64(&object, "null"), 0);
    assert_eq!(jnum64(&object, "missing"), 0);
    assert_eq!(jnum64(&object, "bool"), 0);
    assert_eq!(jnum64(&json!({"v":"-12.9"}), "v"), -12);
    assert_eq!(jnum64(&json!({"v":"bad"}), "v"), 0);
    assert_eq!(jobj(&object, "object").unwrap()["a"], 1);
    assert!(jobj(&object, "array").is_none());
    assert!(jobj(&object, "missing").is_none());
    assert_eq!(jarr(&object, "array").unwrap().len(), 5);
    assert!(jarr(&object, "object").is_none());
    assert_eq!(
        jhashes(&json!({"hashes":{"sha1":"one","sha512":2}})),
        ("one".to_owned(), "2".to_owned())
    );
    assert_eq!(
        jhashes(&json!({"hashes":null})),
        (String::new(), String::new())
    );
    assert_eq!(
        jhashes(&json!({"hashes":[]})),
        (String::new(), String::new())
    );
}

#[test]
fn primary_file_skips_non_objects_and_honors_first_primary() {
    assert!(modrinth_primary_file(&json!({})).is_none());
    assert!(modrinth_primary_file(&json!({"files":null})).is_none());
    assert!(modrinth_primary_file(&json!({"files":[null, 1, "x"]})).is_none());
    let fallback = json!({"files":[null, {"filename":"first"}]});
    let first = modrinth_primary_file(&fallback).unwrap();
    assert_eq!(first["filename"], "first");
    let version = json!({"files":[
        {"filename":"first"},
        {"filename":"second", "primary":true},
        {"filename":"third", "primary":true}
    ]});
    let primary = modrinth_primary_file(&version).unwrap();
    assert_eq!(primary["filename"], "second");
}

fn version_fixture() -> Value {
    json!({
        "project_id":"P1", "version_number":"1.0",
        "loaders":["fabric"], "game_versions":["1.20.1"],
        "files":[
            {"filename":"a.jar", "url":"https://cdn.modrinth.com/a.jar", "size":10},
            {"filename":"b.jar", "url":"https://cdn.modrinth.com/b.jar", "size":20,
             "primary":true, "hashes":{"sha1":"s1", "sha512":"s2"}}
        ]
    })
}
