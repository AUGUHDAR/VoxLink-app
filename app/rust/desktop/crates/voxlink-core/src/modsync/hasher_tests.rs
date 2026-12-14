use super::*;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn write_file(dir: &Path, name: &str, content: &[u8]) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, content).unwrap();
    path
}

#[test]
fn scan_rules_sort_filter_and_do_not_recurse() {
    let dir = TempDir::new().unwrap();
    write_file(dir.path(), "b.jar", b"bbb");
    write_file(dir.path(), "a.JAR", b"aaa");
    write_file(dir.path(), "c.jar.disabled", b"ccc");
    write_file(dir.path(), "d.JAR.DISABLED", b"ddd");
    write_file(dir.path(), "e.jar.part", b"eee");
    write_file(dir.path(), "f.zip.disabled", b"fff");
    write_file(dir.path(), "g.txt", b"ggg");
    write_file(dir.path(), "h", b"hhh");
    fs::create_dir(dir.path().join("nested")).unwrap();
    write_file(&dir.path().join("nested"), "i.jar", b"iii");

    let scan = ModSyncJarScan::list_jars_with_disabled(dir.path());
    assert_eq!(scan.jars.len(), 2);
    assert_eq!(Path::new(&scan.jars[0]).file_name().unwrap(), "a.JAR");
    assert_eq!(Path::new(&scan.jars[1]).file_name().unwrap(), "b.jar");
    assert_eq!(
        scan.disabled,
        BTreeSet::from(["c.jar".into(), "d.JAR".into()])
    );
    assert!(!scan.disabled.contains("d.jar"));
    assert_eq!(ModSyncJarScan::list_jars(dir.path()), scan.jars);
}

#[test]
fn scan_missing_empty_and_file_paths_return_empty_collections() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("missing");
    let file = write_file(dir.path(), "not-a-dir.jar", b"x");
    for path in [PathBuf::new(), missing, file] {
        let scan = ModSyncJarScan::list_jars_with_disabled(path);
        assert!(scan.jars.is_empty());
        assert!(scan.disabled.is_empty());
        assert!(ModSyncJarScan::list_jars(dir.path().join("also-missing")).is_empty());
    }
}

#[test]
fn scan_truncates_only_active_jars_at_1024() {
    let dir = TempDir::new().unwrap();
    for index in 0..(MODSYNC_MAX_JARS + 3) {
        write_file(dir.path(), &format!("{index:04}.jar"), b"x");
    }
    for index in 0..3 {
        write_file(dir.path(), &format!("d{index}.jar.disabled"), b"x");
    }
    let scan = ModSyncJarScan::list_jars_with_disabled(dir.path());
    assert_eq!(scan.jars.len(), MODSYNC_MAX_JARS);
    assert_eq!(scan.disabled.len(), 3);
    assert_eq!(
        Path::new(scan.jars.last().unwrap()).file_name().unwrap(),
        "1023.jar"
    );
    assert_eq!(ModSyncJarScan::new().jars, Vec::<String>::new());
    assert_eq!(ModSyncJarScan::new().disabled, BTreeSet::new());
}

#[test]
fn file_and_byte_hashes_match_known_values() {
    let dir = TempDir::new().unwrap();
    let path = write_file(dir.path(), "abc.jar", b"abc");
    assert_eq!(
        sha1_file(&path).unwrap(),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        sha512_file(&path).unwrap(),
        concat!(
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a",
            "2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        )
    );
    assert_eq!(
        sha1_of_bytes(b"abc"),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        sha1_of_bytes(b""),
        "da39a3ee5e6b4b0d3255bfef95601890afd80709"
    );
    let empty = write_file(dir.path(), "empty.jar", b"");
    assert_eq!(sha1_file(empty).unwrap(), sha1_of_bytes(b""));
}

#[test]
fn hashing_streams_across_buffer_boundaries() {
    let dir = TempDir::new().unwrap();
    let data: Vec<u8> = (0..(MODSYNC_HASH_BUF * 2 + 137))
        .map(|index| (index % 251) as u8)
        .collect();
    let path = write_file(dir.path(), "large.jar", &data);
    assert_eq!(sha1_file(&path).unwrap(), sha1_of_bytes(&data));
    assert_eq!(sha512_file(&path).unwrap().len(), 128);
}

#[test]
fn hash_errors_and_unknown_algorithms_are_reported() {
    let dir = TempDir::new().unwrap();
    assert!(sha1_file(dir.path().join("missing.jar")).is_err());
    assert!(sha512_file(dir.path().join("missing.jar")).is_err());
    let error = hash_file(&dir.path().join("missing.jar"), "MD5").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "digest unavailable: MD5");
}
