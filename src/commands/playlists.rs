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
        PlaylistsCmd::List => "playlist-list",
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

fn mine<T: Transport>(s: &Session<'_, T>, channel: &str) -> Result<Vec<Value>, CliError> {
    let (items, _) = s.list(
        "playlists",
        &[
            ("part", "snippet,status,contentDetails".into()),
            ("maxResults", "50".into()),
            ("mine", "true".into()),
        ],
        None,
    )?;
    items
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
        .collect()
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
    fn lookup<T: Transport>(
        &self,
        s: &Session<'_, T>,
        channel: &str,
    ) -> Result<Option<String>, CliError> {
        let lists = mine(s, channel)?;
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
                if !lists
                    .iter()
                    .any(|p| p["id"] == playlist && p["privacy"] == "private")
                {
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
                    if sn["playlistId"] != playlist || !sn["resourceId"]["videoId"].is_string() {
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
        PlaylistsCmd::List => {
            let ch = ctx.channel()?;
            let s = ctx.session_as(t, &ch)?;
            return Ok(json!({"channel_id":ch.id,"items":mine(&s,&ch.id)?}));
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
    let mut changed = id.is_none();
    if changed && !dry_run {
        confirm::confirm(force, &format!("{prompt} on channel {}?", ch.id))?;
        let key = ledger::sha256_text(&ch.id);
        let _lock = super::posts::edit_lock(ctx, &format!("playlists-{key}.lock"), "playlist")?;
        let mut insert = || {
            if let Some(id) = lookup()? {
                changed = false;
                return Ok(id);
            }
            let expected = match action.insert(&s) {
                Ok(response) => Some(
                    response["id"]
                        .as_str()
                        .filter(|v| !v.is_empty())
                        .ok_or_else(incomplete)?
                        .to_owned(),
                ),
                Err(e) if may_have_landed(&e) => None,
                Err(e) => return Err(e),
            };
            for wait in std::iter::once(0).chain(READ_BACK_WAITS) {
                if wait > 0 {
                    (ctx.sleep)(std::time::Duration::from_secs(wait));
                }
                match lookup() {
                    Ok(Some(found)) if expected.as_ref().is_none_or(|id| *id == found) => {
                        return Ok(found)
                    }
                    Err(e) if !may_have_landed(&e) => break,
                    _ => {}
                }
            }
            Err(CliError::Upstream(
                "The playlist may have changed. Inspect Studio before retrying".into(),
            ))
        };
        id = Some(insert()?);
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
