//! Keep uncertain writes blocked across processes. Mutations run under the
//! resource's edit lock. Previews can inspect a marker but never change it.
use pk_cli_core::{CliError, Reason};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::PathBuf,
};

use super::Ctx;
use crate::ledger::sha256_text;

pub(super) struct Pending {
    path: PathBuf,
    reason: Reason,
    intent: String,
}

impl Pending {
    pub fn playlist(ctx: &Ctx, key: &str) -> Self {
        let name = format!("playlist-{}.pending", sha256_text(key));
        Self {
            path: ctx.lock.path().with_file_name(name),
            reason: Reason::Provider("playlist_change_pending"),
            intent: String::new(),
        }
    }

    pub fn schedule(ctx: &Ctx, channel: &str, id: &str, settings: &str) -> Self {
        let key = serde_json::json!([channel, id]).to_string();
        let name = format!("schedule-{}.pending", sha256_text(&key));
        Self {
            path: ctx.lock.path().with_file_name(name),
            reason: Reason::Provider("schedule_pending"),
            intent: sha256_text(settings),
        }
    }

    pub fn uncertain(&self) -> CliError {
        CliError::Upstream("A previous change needs verification".into())
            .because(self.reason)
            .with_remedy(format!(
                "Inspect Studio before retrying. See README recovery instructions for {}",
                self.path.display()
            ))
    }

    // A torn or unreadable marker cannot establish a successful match.
    pub fn check(&self, matches: bool) -> Result<(), CliError> {
        match fs::read(&self.path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Ok(bytes) if matches && bytes == self.intent.as_bytes() => Ok(()),
            _ => Err(self.uncertain()),
        }
    }

    pub fn reserve(&self) -> Result<(), CliError> {
        let mut options = fs::OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.write(true).create_new(true).open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => return Err(self.uncertain()),
            Err(e) => {
                return Err(CliError::Other(format!(
                    "Cannot record pending change: {e}"
                )))
            }
        };
        file.write_all(self.intent.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|_| self.uncertain())
    }

    pub fn clear(&self) -> Result<(), CliError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err(self.uncertain()),
        }
    }
}
