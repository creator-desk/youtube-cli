//! The upload ledger: one vault entry per video file sent, keyed by the
//! file's SHA-256, so a file is never posted twice by accident and an
//! interrupted upload resumes where it stopped.
//!
//! An entry is open while bytes are still going (it holds the resumable
//! session's URI, which lets anyone holding it add bytes to the upload, so
//! it lives in the vault and not in a plain file), and done once YouTube
//! answered with the video's id. A rerun of `posts create` with the same
//! file resumes an open entry and refuses a done one unless `--again`.
//!
//! Each profile keeps its own ledger, under the prefix its account gives
//! (`<storage name>/upload/`, or `upload/` for the adopted earlier sign-in): a
//! file posted to one channel is not posted to another.

use std::io::Read;
use std::path::Path;

use pk_cli_core::{CliError, Reason};
use pk_cli_secrets::Secret;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::vault::Vault;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The file's SHA-256, hex.
    pub sha256: String,
    pub size: u64,
    pub title: String,
    /// The SHA-256 of the metadata the session was opened with: a rerun
    /// with other details cannot resume it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    /// The resumable session's URI while the upload is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The video's id once YouTube has it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_id: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
}

/// The SHA-256 of `text`, as hex.
pub fn sha256_text(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The file's SHA-256 as hex, read in pieces.
pub fn sha256_file(path: &Path) -> Result<String, CliError> {
    let mut f = std::fs::File::open(path)
        .map_err(|e| CliError::Usage(format!("cannot read {}: {e}", path.display())))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| CliError::Other(format!("reading {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The ledger holds an entry for the file, but it does not read. The caller
/// names the command that removes it, as its profile runs it.
pub const UNREADABLE: Reason = Reason::Provider("ledger_entry_unreadable");

fn name(prefix: &str, sha256: &str) -> String {
    format!("{prefix}{sha256}")
}

pub fn load(vault: &dyn Vault, prefix: &str, sha256: &str) -> Result<Option<Entry>, CliError> {
    let Some(text) = vault.read(&name(prefix, sha256))? else {
        return Ok(None);
    };
    serde_json::from_str(text.expose()).map(Some).map_err(|_| {
        CliError::Other(format!("the upload ledger's entry {sha256} does not read"))
            .because(UNREADABLE)
    })
}

pub fn save(vault: &dyn Vault, prefix: &str, entry: &Entry) -> Result<(), CliError> {
    let text = serde_json::to_string(entry)
        .map_err(|_| CliError::Other("a ledger entry did not serialize".into()))?;
    vault.write(&name(prefix, &entry.sha256), &Secret::new(text))
}

pub fn remove(vault: &dyn Vault, prefix: &str, sha256: &str) -> Result<bool, CliError> {
    vault.delete(&name(prefix, sha256))
}

/// Every entry, newest first. One that does not read is skipped and named
/// in the second value.
pub fn all(vault: &dyn Vault, prefix: &str) -> Result<(Vec<Entry>, Vec<String>), CliError> {
    let mut out = Vec::new();
    let mut bad = Vec::new();
    for n in vault.names()? {
        let Some(sha) = n.strip_prefix(prefix) else {
            continue;
        };
        match load(vault, prefix, sha) {
            Ok(Some(e)) => out.push(e),
            Ok(None) => {}
            Err(_) => bad.push(sha.to_string()),
        }
    }
    out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    Ok((out, bad))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::MemoryVault;

    #[test]
    fn entries_round_trip_and_list_newest_first() {
        let v = MemoryVault::default();
        let e = |sha: &str, at: &str| Entry {
            sha256: sha.into(),
            size: 3,
            title: "t".into(),
            details: None,
            session: None,
            video_id: None,
            started_at: at.into(),
            finished_at: None,
        };
        let p = "work/upload/";
        save(&v, p, &e("aa", "2026-01-01T00:00:00Z")).unwrap();
        save(&v, p, &e("bb", "2026-01-02T00:00:00Z")).unwrap();
        v.write("work/upload/cc", &Secret::new("{nope")).unwrap();
        v.write("work/signin", &Secret::new("{}")).unwrap();
        // Another profile's ledger, and the earlier one, are not this one's.
        save(&v, "home/upload/", &e("dd", "2026-01-03T00:00:00Z")).unwrap();
        save(&v, "upload/", &e("ee", "2026-01-04T00:00:00Z")).unwrap();
        let (all, bad) = all(&v, p).unwrap();
        assert_eq!(
            all.iter().map(|e| e.sha256.as_str()).collect::<Vec<_>>(),
            ["bb", "aa"]
        );
        assert_eq!(bad, ["cc"]);
        assert!(remove(&v, p, "aa").unwrap());
        assert!(load(&v, p, "aa").unwrap().is_none());
        assert!(load(&v, "upload/", "ee").unwrap().is_some());
    }

    #[test]
    fn a_file_hashes_in_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("v.mp4");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha256_file(&p).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_file(&dir.path().join("none.mp4"))
                .unwrap_err()
                .exit_code(),
            2
        );
    }
}
