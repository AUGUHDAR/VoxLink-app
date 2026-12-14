use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use sha2::Sha512;
use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

pub const MODSYNC_MAX_JARS: usize = 1024;
pub const MODSYNC_HASH_BUF: usize = 64 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModSyncJarScan {
    pub jars: Vec<String>,
    pub disabled: BTreeSet<String>,
}

impl ModSyncJarScan {
    pub fn new() -> Self {
        Self::default()
    }

    /// ModSyncFileHasher.java:28-83. Only direct regular children are scanned.
    pub fn list_jars_with_disabled(dir: impl AsRef<Path>) -> Self {
        let mut out = Self::new();
        let dir = dir.as_ref();
        if dir.as_os_str().is_empty() || !dir.is_dir() {
            return out;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return out;
        };

        let mut named = Vec::new();
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_file() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let lower = name.to_lowercase();
            if lower.ends_with(".part")
                || (lower.ends_with(".disabled") && !lower.ends_with(".jar.disabled"))
                || !(lower.ends_with(".jar") || lower.ends_with(".jar.disabled"))
            {
                continue;
            }
            named.push((name.to_owned(), entry.path()));
        }
        named.sort_by(|left, right| left.0.cmp(&right.0));

        for (name, path) in named {
            if name.to_lowercase().ends_with(".jar.disabled") {
                // Trim the suffix from the original spelling, exactly like Go's
                // strings.TrimSuffix (case-sensitive removal of ".disabled").
                out.disabled
                    .insert(name[..name.len() - ".disabled".len()].to_owned());
            } else {
                out.jars.push(path.to_string_lossy().into_owned());
            }
        }
        if out.jars.len() + out.disabled.len() > MODSYNC_MAX_JARS {
            out.jars.truncate(MODSYNC_MAX_JARS);
        }
        out
    }

    pub fn list_jars(dir: impl AsRef<Path>) -> Vec<String> {
        Self::list_jars_with_disabled(dir).jars
    }
}

/// ModSyncFileHasher.java:110-122.
pub fn sha1_of_bytes(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

pub fn sha1_file(path: impl AsRef<Path>) -> io::Result<String> {
    hash_file_with_algorithm(path.as_ref(), HashAlgorithm::Sha1)
}

pub fn sha512_file(path: impl AsRef<Path>) -> io::Result<String> {
    hash_file_with_algorithm(path.as_ref(), HashAlgorithm::Sha512)
}

/// ModSyncFileHasher.java:124-146: stream with a 64 KiB buffer and lowercase hex.
pub fn hash_file(path: &Path, algorithm: &str) -> io::Result<String> {
    let algorithm = match algorithm {
        "SHA-1" => HashAlgorithm::Sha1,
        "SHA-512" => HashAlgorithm::Sha512,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("digest unavailable: {other}"),
            ));
        }
    };
    hash_file_with_algorithm(path, algorithm)
}

fn hash_file_with_algorithm(path: &Path, algorithm: HashAlgorithm) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut buffer = [0_u8; MODSYNC_HASH_BUF];
    let mut sha1 = Sha1::new();
    let mut sha512 = Sha512::new();
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        match algorithm {
            HashAlgorithm::Sha1 => sha1.update(&buffer[..count]),
            HashAlgorithm::Sha512 => sha512.update(&buffer[..count]),
        }
    }
    Ok(match algorithm {
        HashAlgorithm::Sha1 => hex::encode(sha1.finalize()),
        HashAlgorithm::Sha512 => hex::encode(sha512.finalize()),
    })
}

#[derive(Clone, Copy)]
enum HashAlgorithm {
    Sha1,
    Sha512,
}

/// Helper for tests and callers that need a unique writable temporary path.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> io::Result<Self> {
        for attempt in 0..100 {
            let path = std::env::temp_dir().join(format!(
                "voxlink-modsync-{}-{}-{attempt}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a unique temporary directory",
        ))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
