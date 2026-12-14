use super::*;

#[test]
fn store_roundtrip_and_secret_stays_in_disk() {
    let directory = std::env::temp_dir().join(format!("voxlink-ticket-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let settings = directory.join("settings.json");
    let store = TicketStore::new(&settings);
    store.upsert("ticket1", "secret1", 123).unwrap();
    assert_eq!(store.secret_of("ticket1"), "secret1");
    let view = store.view().to_json_string();
    assert!(!view.contains("secret1"));
    assert!(view.contains("ticket1"));
    let raw = std::fs::read_to_string(store.path()).unwrap();
    assert!(raw.contains("\"secret\": \"secret1\""));
    std::fs::remove_dir_all(directory).unwrap();
}
