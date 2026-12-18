//! Private collection management. A lost insert response is reconciled by
//! reading membership or the owner's exact playlist, never by inserting twice.

use pk_cli_core::{confirm, output, transport::Transport, CliError};
use serde_json::{json, Value};

use super::{
    channel::{may_have_landed, READ_BACK_WAITS},
    check_id, Ctx,
};
use crate::{
    cli::{PlaylistWrite, PlaylistsCmd},
    ledger,
    session::Session,
    upload, youtube,
};

pub fn run<T: Transport>(ctx: &Ctx, cmd: &PlaylistsCmd, t: &T) -> Result<(), CliError> {
    let schema = match cmd {
        PlaylistsCmd::List { .. } => "playlist-list",
        PlaylistsCmd::Add { .. } => "playlist-add",
        PlaylistsCmd::CreatePrivate { .. } => "playlist-create",
    };
    output::emit(ctx.json(), schema, document(ctx, cmd, t)?, |v| {
        output::kv(v, 0)
    });
    Ok(())
}

fn incomplete() -> CliError {
    CliError::Upstream("Incomplete playlist data. Check YouTube Studio".into())
}

fn mine<T: Transport>(
    s: &Session<'_, T>,
    channel: &str,
    limit: Option<usize>,
) -> Result<(Vec<Value>, bool), CliError> {
    let (items, more) = s.list(
        "playlists",
        &[
            ("part", "snippet,status,contentDetails".into()),
            ("maxResults", "50".into()),
            ("mine", "true".into()),
        ],
        limit,
    )?;
    let rows = items
        .into_iter()
        .map(|p| {
            let snippet = &p["snippet"];
            if snippet["channelId"] != channel {
                return Err(incomplete());
            }
            let id = p["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(incomplete)?;
            check_id("playlist", id)?;
            let title = snippet["title"].as_str().ok_or_else(incomplete)?;
            let privacy = p["status"]["privacyStatus"]
                .as_str()
                .ok_or_else(incomplete)?;
            let mut row = json!({"id":id,"title":title,"privacy":privacy,
            "description":snippet["description"].as_str().unwrap_or_default()});
            if let Some(count) = youtube::count(&p["contentDetails"]["itemCount"]) {
                row["item_count"] = json!(count);
            }
            Ok(row)
        })
        .collect::<Result<_, _>>()?;
    Ok((rows, more))
}

enum Change<'a> {
    Create {
        title: &'a str,
        description: &'a str,
    },
    Add {
        playlist: &'a str,
        video: &'a str,
    },
}

impl Change<'_> {
    fn marker(&self, ctx: &Ctx, channel: &str) -> std::path::PathBuf {
        let key = match self {
            Self::Create { title, .. } => json!([channel, "create", title.trim().to_lowercase()]),
            Self::Add { playlist, video } => json!([channel, "add", playlist, video]),
        };
        let digest = ledger::sha256_text(&key.to_string());
        ctx.lock
            .path()
            .with_file_name(format!("playlist-{digest}.pending"))
    }

    fn lookup<T: Transport>(
        &self,
        s: &Session<'_, T>,
        channel: &str,
    ) -> Result<Option<String>, CliError> {
        let (lists, _) = mine(s, channel, None)?;
        match *self {
            Self::Create { title, description } => {
                let mut same = lists.iter().filter(|p| {
                    p["title"]
                        .as_str()
                        .is_some_and(|x| x.trim().to_lowercase() == title.to_lowercase())
                });
                let Some(p) = same.next() else {
                    return Ok(None);
                };
                if same.next().is_some()
                    || p["privacy"] != "private"
                    || p["description"] != description
                    || p["title"] != title
                {
                    return Err(CliError::Usage(
                        "A playlist already uses that title. Inspect playlists list".into(),
                    ));
                }
                Ok(p["id"].as_str().map(str::to_owned))
            }
            Self::Add { playlist, video } => {
                let list = lists.iter().find(|p| p["id"] == playlist).ok_or_else(|| {
                    CliError::NotFound("Playlist not found on this channel".into())
                })?;
                if list["privacy"] != "private" {
                    return Err(CliError::Usage(
                        "Choose a private playlist owned by this channel".into(),
                    ));
                }
                if !youtube::videos(s, &[video.to_owned()])?
                    .iter()
                    .any(|v| v["id"] == video && v["snippet"]["channelId"] == channel)
                {
                    return Err(CliError::NotFound(
                        "Choose a video owned by this channel".into(),
                    ));
                }
                let (items, _) = s.list(
                    "playlistItems",
                    &[
                        ("part", "snippet".into()),
                        ("playlistId", playlist.into()),
                        ("maxResults", "50".into()),
                    ],
                    None,
                )?;
                for item in items {
                    let sn = &item["snippet"];
                    if sn["playlistId"] != playlist
                        || sn["resourceId"]["videoId"]
                            .as_str()
                            .is_none_or(|v| v.trim().is_empty())
                    {
                        return Err(incomplete());
                    }
                    if sn["resourceId"]["videoId"] == video {
                        return item["id"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(|id| Some(id.to_owned()))
                            .ok_or_else(incomplete);
                    }
                }
                Ok(None)
            }
        }
    }
    fn insert<T: Transport>(&self, s: &Session<'_, T>) -> Result<Value, CliError> {
        match *self{
            Self::Create{title,description}=>s.write("POST","playlists",&[("part","snippet,status".into())],
                &json!({"snippet":{"title":title,"description":description},"status":{"privacyStatus":"private"}})),
            Self::Add{playlist,video}=>s.write("POST","playlistItems",&[("part","snippet".into())],
                &json!({"snippet":{"playlistId":playlist,"resourceId":{"kind":"youtube#video","videoId":video}}})),
        }
    }
}

pub fn document<T: Transport>(ctx: &Ctx, cmd: &PlaylistsCmd, t: &T) -> Result<Value, CliError> {
    let normalized;
    let (action, write, prompt, mut doc) = match cmd {
        PlaylistsCmd::List { limit } => {
            if *limit == Some(0) {
                return Err(CliError::Usage("--limit must be at least 1".into()));
            }
            let ch = ctx.channel()?;
            let s = ctx.session_as(t, &ch)?;
            let (items, more) = mine(&s, &ch.id, *limit)?;
            return Ok(json!({"channel_id":ch.id,"items":items,"more":more}));
        }
        PlaylistsCmd::CreatePrivate {
            title,
            description,
            write,
        } => {
            normalized = upload::title(Some(title), "")?;
            if description.len() > 5000 || description.contains(['<', '>']) {
                return Err(CliError::Usage(
                    "Use up to 5000 bytes without angle brackets".into(),
                ));
            }
            (
                Change::Create {
                    title: &normalized,
                    description,
                },
                write,
                format!("Create private playlist {normalized:?} with description {description:?}"),
                json!({"title":normalized,"description":description,"privacy":"private"}),
            )
        }
        PlaylistsCmd::Add {
            playlist,
            video,
            write,
        } => {
            check_id("playlist", playlist)?;
            check_id("video", video)?;
            (
                Change::Add { playlist, video },
                write,
                format!("Add {video} to private playlist {playlist}"),
                json!({"playlist_id":playlist,"video_id":video}),
            )
        }
    };
    let PlaylistWrite { dry_run, force } = *write;
    let ch = ctx.channel()?;
    confirm::require_confirmable(
        dry_run || force,
        ctx.common.interactive(),
        "Update private playlists",
    )?;
    let s = ctx.session_as(t, &ch)?;
    let lookup = || action.lookup(&s, &ch.id);
    let mut id = lookup()?;
    let marker = action.marker(ctx, &ch.id);
    let mut changed = id.is_none();
    if !dry_run {
        if changed {
            confirm::confirm(force, &format!("{prompt} on channel {}?", ch.id))?;
        }
        let key = ledger::sha256_text(&ch.id);
        let _lock = super::posts::edit_lock(ctx, &format!("playlists-{key}.lock"), "playlist")?;
        if let Some(found) = lookup()? {
            id = Some(found);
            changed = false;
            clear_marker(&marker)?;
        } else if !changed {
            return Err(CliError::Usage("Playlist changed. Preview again".into()));
        } else {
            // The lock serializes processes. The marker survives a crash or lagging
            // read after the lock is released, so a second caller cannot insert.
            reserve(&marker)?;
            let expected = match action.insert(&s) {
                Ok(response) => response["id"]
                    .as_str()
                    .filter(|v| !v.trim().is_empty())
                    .map(str::to_owned),
                Err(e) if may_have_landed(&e) => None,
                Err(e) => {
                    clear_marker(&marker)?;
                    return Err(e);
                }
            };
            for wait in std::iter::once(0).chain(READ_BACK_WAITS) {
                if wait > 0 {
                    (ctx.sleep)(std::time::Duration::from_secs(wait));
                }
                match lookup() {
                    Ok(Some(found)) if expected.as_ref().is_none_or(|id| *id == found) => {
                        clear_marker(&marker)?;
                        id = Some(found);
                        break;
                    }
                    Err(e) if !may_have_landed(&e) => break,
                    _ => {}
                }
            }
            if id.is_none() {
                return Err(uncertain(&marker));
            }
        }
    }
    let mut result = json!({"channel_id":ch.id});
    if let Some(id) = id {
        result["id"] = json!(id);
    }
    result
        .as_object_mut()
        .unwrap()
        .append(doc.as_object_mut().unwrap());
    let mut doc = result;
    doc["dry_run"] = json!(dry_run);
    doc["changed"] = json!(changed);
    doc["verified"] = json!(!dry_run);

    Ok(doc)
}

fn uncertain(path: &std::path::Path) -> CliError {
    CliError::Upstream(format!(
        "A playlist change may be pending. Inspect Studio before retrying. Recovery marker: {}",
        path.display()
    ))
}

fn reserve(path: &std::path::Path) -> Result<(), CliError> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.write(true).create_new(true).open(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(uncertain(path)),
        Err(e) => Err(CliError::Other(format!(
            "Cannot record pending playlist change: {e}"
        ))),
    }
}

fn clear_marker(path: &std::path::Path) -> Result<(), CliError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CliError::Other(format!(
            "Cannot clear playlist recovery marker. Inspect Studio: {e}"
        ))),
    }
}
