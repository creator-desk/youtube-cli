//! `youtube posts create|list|get|uploads|forget`.

use std::path::Path;

use pk_cli_config::profile::{ProfileName, StorageName};
use pk_cli_core::list::Paged;
use pk_cli_core::transport::Transport;
use pk_cli_core::{confirm, output, CliError, Reason};
use pk_cli_social::PostCreate;
use serde_json::{json, Map, Value};

use super::{check_id, size, to_json, transport, Ctx, BIN};
use crate::cli::{CreateArgs, ListArgs, PostsCmd};
use crate::config::Config;
use crate::google;
use crate::ledger::{self, Entry};
use crate::session::Session;
use crate::upload::{self, Draft, Privacy};
use crate::vault;
use crate::youtube::{self, PLATFORM};

/// The reason of a refused `--category`. Its message names a command with
/// `--profile`, and a caller must not take it for a refused profile.
const CATEGORY_INVALID: Reason = Reason::Provider("category_invalid");

pub fn run(ctx: &Ctx, cmd: &PostsCmd) -> Result<(), CliError> {
    match cmd {
        PostsCmd::Schedule {
            id,
            publish_at,
            dry_run,
            force,
        } => {
            let doc =
                super::release::schedule(ctx, id, publish_at, *dry_run, *force, &transport()?)?;
            output::emit(ctx.json(), "post-schedule", doc, |v| output::kv(v, 0));
            Ok(())
        }
        PostsCmd::Thumbnail {
            id,
            image,
            dry_run,
            force,
        } => {
            let doc = super::release::thumbnail(ctx, id, image, *dry_run, *force, &transport()?)?;
            output::emit(ctx.json(), "post-thumbnail", doc, |v| output::kv(v, 0));
            Ok(())
        }
        PostsCmd::Edit {
            id,
            title,
            description,
            dry_run,
            force,
        } => {
            let doc = edit_fields(
                ctx,
                id,
                title.as_deref(),
                description.as_deref(),
                *dry_run,
                *force,
                &transport()?,
            )?;
            output::emit(ctx.json(), "post-update", doc, |v| {
                output::kv(&edit_display(v), 0)
            });
            Ok(())
        }
        PostsCmd::Create(a) => create(ctx, a, &transport()?),
        PostsCmd::List(a) => list(ctx, a, &transport()?),
        PostsCmd::Get { id } => get(ctx, id, &transport()?),
        PostsCmd::Uploads => uploads(ctx),
        PostsCmd::Recover {
            storage_name,
            include_no_channel,
        } => recover(ctx, storage_name, *include_no_channel),
        PostsCmd::Forget {
            sha256,
            dry_run,
            force,
        } => forget(ctx, sha256, *dry_run, *force),
    }
}

/// Everything `posts create` was given, checked, with nothing read from
/// the Keychain or the network.
pub fn draft(a: &CreateArgs, cfg: &Config, now: jiff::Timestamp) -> Result<Draft, CliError> {
    let content_type = upload::content_type(&a.video)?;
    let size = upload::check_file(&a.video)?;
    let caption = match (&a.caption, &a.caption_file) {
        (Some(c), _) => c.clone(),
        (None, Some(path)) => read_text(path, "a caption")?,
        (None, None) => return Err(CliError::Usage("give --caption or --caption-file".into())),
    };
    let title = upload::title(a.title.as_deref(), &caption)?;
    let description = upload::description(&caption)?;
    let tags = upload::tags(&a.tags)?;
    let (privacy, publish_at) = match (&a.privacy, &a.publish_at) {
        (Some(p), None) => (Privacy::parse(p)?, None),
        (None, Some(at)) => (
            Privacy::Private,
            Some(upload::publish_at(at, &cfg.zone()?, now)?),
        ),
        _ => {
            return Err(CliError::Usage(
                "say who sees it: --privacy public|unlisted|private, or --publish-at <TIME>".into(),
            ))
        }
    };
    if let Some(c) = &a.category {
        if c.is_empty() || !c.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(CliError::Usage(format!(
                "--category `{c}` is not a category id (`{BIN} --profile <NAME> categories` lists \
                 them)"
            ))
            .because(CATEGORY_INVALID));
        }
    }
    if let Some(l) = &a.language {
        check_language(l)?;
    }
    let made_for_kids = if a.made_for_kids {
        true
    } else if a.not_made_for_kids {
        false
    } else {
        cfg.made_for_kids.unwrap_or(false)
    };
    Ok(Draft {
        file: a.video.clone(),
        size,
        content_type,
        title,
        description,
        tags,
        privacy,
        publish_at,
        made_for_kids,
        synthetic_media: a.synthetic_media,
        paid_promotion: a.paid_promotion,
        category: a.category.clone().or_else(|| cfg.category_id.clone()),
        language: a.language.clone().or_else(|| cfg.default_language.clone()),
        notify_subscribers: !a.no_notify,
    })
}

/// A text file of at most 64 KiB, for `what` (`a caption`) in an error.
pub fn read_text(path: &Path, what: &str) -> Result<String, CliError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| CliError::Usage(format!("cannot read {}: {e}", path.display())))?;
    if meta.len() > 64 * 1024 {
        return Err(CliError::Usage(format!(
            "{} is larger than {what} can be",
            path.display()
        )));
    }
    std::fs::read_to_string(path)
        .map_err(|e| CliError::Usage(format!("cannot read {} as UTF-8 text: {e}", path.display())))
}

/// A BCP-47 language tag as YouTube takes it: letters, digits and `-`.
pub fn check_language(l: &str) -> Result<(), CliError> {
    let ok = (2..=35).contains(&l.len())
        && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && l.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
    if ok {
        Ok(())
    } else {
        Err(CliError::Usage(format!(
            "`{l}` is not a language tag (en, en-US, nl)"
        )))
    }
}

/// The `post-create/v1` document of a dry run.
fn dry_run_doc(d: &Draft) -> Result<Value, CliError> {
    let mut pc = PostCreate::new(PLATFORM, "dry_run");
    pc.caption = Some(d.description.clone());
    pc.video = Some(d.file.display().to_string());
    pc.scheduled_at = d.publish_at.clone();
    pc.extra = extras([
        ("title", json!(d.title)),
        ("privacy", json!(d.privacy.as_str())),
        ("visibility", json!(d.privacy.as_str())),
        ("size", json!(d.size)),
        ("content_type", json!(d.content_type)),
        ("notify_subscribers", json!(d.notify_subscribers)),
        ("request", d.resource()),
    ]);
    to_json(&pc)
}

/// YouTube's own fields on a `post-create/v1`, beside the profile's.
fn extras<const N: usize>(fields: [(&str, Value); N]) -> Map<String, Value> {
    fields
        .into_iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

fn prompt(d: &Draft, channel: &str) -> String {
    format!(
        "Upload {} ({}) to YouTube channel {channel} as \"{}\", {}?",
        d.file.display(),
        size(d.size),
        d.title,
        d.visibility()
    )
}

pub fn create<T: Transport>(ctx: &Ctx, a: &CreateArgs, t: &T) -> Result<(), CliError> {
    let doc = create_doc(ctx, a, t)?;
    output::emit(ctx.json(), "post-create", doc, |v| {
        if v["dry_run"] == true {
            println!(
                "Dry run: would upload {} as \"{}\", {}. Nothing was sent.",
                v["video"].as_str().unwrap_or("-"),
                v["title"].as_str().unwrap_or("-"),
                v["scheduled_at"]
                    .as_str()
                    .map(|t| format!("scheduled for {t}"))
                    .unwrap_or_else(|| v["privacy"].as_str().unwrap_or("-").to_string())
            );
            return;
        }
        println!(
            "Uploaded \"{}\": {} ({})",
            v["title"].as_str().unwrap_or("-"),
            v["url"].as_str().unwrap_or("-"),
            match v["status"].as_str() {
                Some("scheduled") => format!(
                    "private until {}",
                    v["scheduled_at"].as_str().unwrap_or("-")
                ),
                Some(s) => s.to_string(),
                None => "-".into(),
            }
        );
        println!("Video id: {}", v["id"].as_str().unwrap_or("-"));
    });
    Ok(())
}

/// The upload, and its `post-create/v1` document.
pub fn create_doc<T: Transport>(ctx: &Ctx, a: &CreateArgs, t: &T) -> Result<Value, CliError> {
    let cfg = ctx.config()?;
    let d = draft(a, &cfg, jiff::Timestamp::now())?;
    if a.dry_run {
        return dry_run_doc(&d);
    }
    let channel = ctx.channel()?;
    ctx.client_id(&cfg)?;

    let question = prompt(&d, &channel.title);
    // Nothing reads the Keychain for a question that cannot be asked.
    confirm::require_confirmable(a.force, ctx.common.interactive(), &question)?;

    // What the ledgers refuse or warn of is said before the question.
    let sha = ledger::sha256_file(&d.file)?;
    let details = ledger::sha256_text(&d.resource().to_string());
    let own = ledger_entry(ctx, &sha)?;
    let before = own.clone();
    let posted = |e: &Entry, id: &str| {
        CliError::Usage(format!(
            "{} was already posted as {} on {}",
            d.file.display(),
            google::watch_url(id, false),
            e.finished_at.as_deref().unwrap_or(&e.started_at)
        ))
        .because(ledger::ALREADY_POSTED)
        .with_remedy("give --again to post it a second time")
    };
    if let (Some(e), false) = (&own, a.again) {
        if let Some(id) = &e.video_id {
            return Err(posted(e, id));
        }
    }
    let mut doubts = Vec::new();
    if !a.again {
        // Also when this profile's own try is resumed: the run that began it
        // said so, and failed before it could report it.
        let open = own.as_ref().is_some_and(|e| e.session.is_some());
        doubts = refuse_repeat(ctx, &sha, &channel.id, &d.file, open)?;
    }
    let mut entry = match own {
        Some(e) if e.session.is_some() && e.video_id.is_none() => {
            // The session takes bytes for the channel it was opened on,
            // whoever sends them.
            if let Some(other) = e.channel.as_ref().filter(|c| **c != channel.id) {
                return Err(CliError::Usage(format!(
                    "an upload of {} is open on channel {other}, and this profile is now \
                     signed in as {}",
                    d.file.display(),
                    channel.id
                ))
                .because(ledger::UPLOAD_UNFINISHED)
                .with_remedy(format!(
                    "`{}` drops it, to post the file to this channel",
                    ctx.profile()?.command(&format!("posts forget {sha}"))
                )));
            }
            if e.details.as_deref() != Some(details.as_str()) {
                return Err(CliError::Usage(format!(
                    "an upload of {} is open with other details (title \"{}\"); a resumed \
                     upload keeps the details it was opened with",
                    d.file.display(),
                    e.title
                ))
                .because(ledger::UPLOAD_UNFINISHED)
                .with_remedy(format!(
                    "run the same command as before to finish it, or `{}` to start \
                     over",
                    ctx.profile()?.command(&format!("posts forget {sha}"))
                )));
            }
            ctx.note("Resuming the upload this file started before.");
            e
        }
        _ => Entry {
            sha256: sha.clone(),
            size: d.size,
            title: d.title.clone(),
            channel: Some(channel.id.clone()),
            details: Some(details.clone()),
            session: None,
            video_id: None,
            started_at: stamp(),
            finished_at: None,
        },
    };
    let resumed = entry.session.is_some();
    confirm::confirm(a.force, &question)?;
    // The question can stand for long.
    let now = ledger_entry(ctx, &sha)?;
    if now != before {
        if let Some(e) = &now {
            if let Some(id) = &e.video_id {
                return Err(posted(e, id));
            }
        }
        return Err(CliError::Other(format!(
            "the upload record of {} changed while this command waited; nothing was sent",
            d.file.display()
        ))
        .with_remedy(format!(
            "`{}` shows it as it is now; then run the same command again",
            ctx.profile()?.command("posts uploads")
        )));
    }
    let s = ctx.session_as(t, &channel)?;
    let video = send(ctx, &s, &d, &mut entry)?;
    let id = youtube::text(&video["id"])
        .ok_or_else(|| CliError::Upstream("YouTube finished the upload without an id".into()))?;
    entry.video_id = Some(id.clone());
    let session = entry.session.take();
    entry.finished_at = Some(stamp());
    if let Err(e) = record_done(ctx, &entry, session.as_deref()) {
        eprintln!(
            "warning: the video is up ({id}), but the upload ledger was not updated ({}); a \
             rerun of this file would not know it was posted",
            e.message()
        );
    }

    // Report from a read-back; the insert's own answer if that read fails.
    let (resource, verified) = match youtube::videos(&s, std::slice::from_ref(&id)) {
        Ok(v) if !v.is_empty() => (v[0].clone(), true),
        Ok(_) => (video.clone(), false),
        Err(e) if e.is_auth() => return Err(e),
        Err(e) => {
            eprintln!("warning: reading the video back failed: {}", e.message());
            (video.clone(), false)
        }
    };
    let post = youtube::post(&resource)?;
    let status = if d.publish_at.is_some() {
        "scheduled"
    } else if d.privacy == Privacy::Private {
        "private"
    } else if youtube::extra(&post, "upload_status") == Some("processed") {
        "published"
    } else {
        "processing"
    };
    let mut pc = PostCreate::new(PLATFORM, status);
    pc.url = Some(google::watch_url(
        &id,
        post.kind.as_deref() == Some("short"),
    ));
    pc.id = Some(id);
    pc.caption = post.caption.clone();
    pc.video = Some(d.file.display().to_string());
    pc.scheduled_at = post.scheduled_at.clone().or_else(|| d.publish_at.clone());
    pc.extra = extras([
        ("title", json!(post.title)),
        ("privacy", json!(youtube::extra(&post, "privacy"))),
        ("visibility", json!(post.visibility)),
        (
            "upload_status",
            json!(youtube::extra(&post, "upload_status")),
        ),
        ("resumed", json!(resumed)),
        ("verified", json!(verified)),
        ("sha256", json!(sha)),
        ("ownerless_uploads", json!(doubts)),
    ]);
    to_json(&pc)
}

/// Open a session (or resume the entry's) and send the file. A session
/// that has expired is replaced once.
fn send<T: Transport>(
    ctx: &Ctx,
    s: &Session<'_, T>,
    d: &Draft,
    entry: &mut Entry,
) -> Result<Value, CliError> {
    let progress = |sent: u64, total: u64| {
        if !ctx.common.quiet {
            eprintln!(
                "  {} of {} ({}%)",
                size(sent),
                size(total),
                sent * 100 / total.max(1)
            );
        }
    };
    for attempt in 0..2 {
        let session = match &entry.session {
            Some(u) => {
                upload::check_session(u, &s.upload_base)?;
                u.clone()
            }
            None => {
                let u = upload::open_session(s, &s.upload_base, d)?;
                entry.session = Some(u.clone());
                entry.details = Some(ledger::sha256_text(&d.resource().to_string()));
                record_open(ctx, entry)?;
                u
            }
        };
        match upload::send_file(s, &session, d, ctx.piece, &progress) {
            Ok(v) => return Ok(v),
            Err(e) if e.reason() == Some(upload::EXPIRED) && attempt == 0 => {
                ctx.note("The upload session had expired; starting the upload again.");
                entry.session = None;
                entry.started_at = stamp();
            }
            Err(e) => return Err(e),
        }
    }
    Err(CliError::Upstream(
        "YouTube's new upload session expired at once".into(),
    ))
}

/// Record an opened upload before any of the file is sent. The profile must
/// still be the one this run resolved at its start: a removal meanwhile
/// deleted its ledger, and a record written after it is one no later run would
/// look at, so the file could post twice. A rename leaves the ledger where it
/// is.
///
/// `profiles remove` holds the same refresh lock from before the entries go
/// until the profile is out of the config. One that had to stop in between
/// left the profile in the config with its sign-in gone, which its file shows
/// without the key being read.
fn record_open(ctx: &Ctx, entry: &Entry) -> Result<(), CliError> {
    ctx.lock.hold(|| {
        ctx.update_config(|cfg| {
            let prof = ctx.unchanged(cfg)?;
            if !ctx.vault.contains(&prof.signin)? {
                return Err(CliError::Other(format!(
                    "profile `{}` was signed out or removed while this command ran; \
                     nothing of the video was sent",
                    prof.name
                ))
                .with_remedy(format!(
                    "`{BIN} profiles list` names the profiles; run the command again with one"
                )));
            }
            ledger::save(ctx.vault.as_ref(), &prof.uploads, entry)
        })
    })
}

/// Record a finished upload over its open record, also when the profile was
/// signed out while the file was going up.
fn record_done(ctx: &Ctx, entry: &Entry, session: Option<&str>) -> Result<(), CliError> {
    let found = ctx.lock.hold(|| {
        ctx.update_config(|cfg| {
            let prof = ctx.unchanged(cfg)?;
            let open = ledger::load(ctx.vault.as_ref(), &prof.uploads, &entry.sha256);
            let ours = matches!(open, Ok(Some(e)) if e.session.is_some() && e.session.as_deref() == session);
            if ours {
                ledger::save(ctx.vault.as_ref(), &prof.uploads, entry)?;
            }
            Ok(ours)
        })
    })?;
    if found {
        Ok(())
    } else {
        // `posts forget` took the open record; the post is still worth one.
        record_open(ctx, entry)
    }
}

fn stamp() -> String {
    let now = jiff::Timestamp::now();
    now.round(jiff::Unit::Second).unwrap_or(now).to_string()
}

/// `--since`/`--until` as ISO days, checked.
fn day(flag: &str, v: Option<&str>) -> Result<Option<String>, CliError> {
    match v {
        None => Ok(None),
        Some(s) => {
            pk_cli_core::dates::parse_iso(s).map_err(|_| {
                CliError::Usage(format!("{flag} takes a day, YYYY-MM-DD, not `{s}`"))
            })?;
            Ok(Some(s.to_string()))
        }
    }
}

pub fn list<T: Transport>(ctx: &Ctx, a: &ListArgs, t: &T) -> Result<(), CliError> {
    let doc = list_doc(ctx, a, t)?;
    output::emit(ctx.json(), "post-list", doc, |v| {
        let rows: Vec<Value> = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| {
                json!({
                    "id": p["id"],
                    "when": match (p["published_at"].as_str(), p["scheduled_at"].as_str()) {
                        (Some(t), _) => t.get(..10).unwrap_or(t).to_string(),
                        (None, Some(t)) => format!("{} (scheduled)", t.get(..10).unwrap_or(t)),
                        (None, None) => "-".to_string(),
                    },
                    "privacy": p["privacy"],
                    "kind": p["kind"],
                    "views": p["views"],
                    "likes": p["likes"],
                    "comments": p["comments"],
                    "title": crate::comments::one_line(p["title"].as_str().unwrap_or_default(), 48),
                })
            })
            .collect();
        output::table(&rows);
        for w in v["warnings"].as_array().into_iter().flatten() {
            eprintln!("note: {}", w["message"].as_str().unwrap_or_default());
        }
    });
    Ok(())
}

/// The channel's videos as `post-list/v1`.
pub fn list_doc<T: Transport>(ctx: &Ctx, a: &ListArgs, t: &T) -> Result<Value, CliError> {
    if a.limit == 0 {
        return Err(CliError::Usage("--limit must be at least 1".into()));
    }
    let since = day("--since", a.since.as_deref())?;
    let until = day("--until", a.until.as_deref())?;
    if let (Some(f), Some(u)) = (&since, &until) {
        if f > u {
            return Err(CliError::Usage(format!("--since {f} is after --until {u}")));
        }
    }
    let channel = ctx.channel()?;
    let s = ctx.session(t)?;
    let (ids, more) = youtube::upload_ids(
        &s,
        &channel.uploads,
        since.as_deref(),
        until.as_deref(),
        a.limit,
    )?;
    let raw = youtube::videos(&s, &ids)?;
    let posts = raw
        .iter()
        .map(youtube::post)
        .collect::<Result<Vec<_>, _>>()?;
    let mut page = Paged::new("post", posts);
    if more {
        page.warn(
            "truncated",
            format!(
                "more videos than --limit {}; raise it to see older ones",
                a.limit
            ),
        );
    }
    if raw.len() < ids.len() {
        page.warn(
            "missing",
            format!(
                "{} video(s) in the uploads playlist did not read back (deleted, or still \
                 being created)",
                ids.len() - raw.len()
            ),
        );
    }
    to_json(&page)
}

pub fn get<T: Transport>(ctx: &Ctx, id: &str, t: &T) -> Result<(), CliError> {
    let doc = get_doc(ctx, id, t)?;
    output::emit(ctx.json(), "post", doc, |v| {
        let mut shown = v.clone();
        if let Some(c) = shown["caption"].as_str() {
            shown["caption"] = json!(crate::comments::one_line(c, 200));
        }
        // Counts YouTube does not report are null in JSON; left out here.
        if let Some(o) = shown.as_object_mut() {
            o.retain(|_, x| !x.is_null());
        }
        output::kv(&shown, 0)
    });
    Ok(())
}

/// One of the channel's videos as `post/v1`.
pub fn get_doc<T: Transport>(ctx: &Ctx, id: &str, t: &T) -> Result<Value, CliError> {
    check_id("video", id)?;
    let channel = ctx.channel()?;
    let s = ctx.session(t)?;
    let raw = youtube::videos(&s, &[id.to_string()])?;
    let v = raw.first().ok_or_else(|| {
        CliError::NotFound(format!("YouTube has no video {id} this channel can see"))
    })?;
    if v["snippet"]["channelId"]
        .as_str()
        .is_some_and(|c| c != channel.id)
    {
        return Err(CliError::NotFound(format!(
            "video {id} is not on channel {}",
            channel.title
        )));
    }
    to_json(&youtube::post(v)?)
}

fn uploads(ctx: &Ctx) -> Result<(), CliError> {
    let doc = uploads_doc(ctx)?;
    output::emit(ctx.json(), "upload-list", doc, |v| {
        let (rows, any_lost) = upload_rows(v);
        output::table(&rows);
        if any_lost {
            eprintln!(
                "note: an entry with a name in `storage_name` is in a ledger no profile has. \
                 `{BIN} --profile <NAME> posts recover <STORAGE_NAME>` takes it over; `posts \
                 forget` does not remove it"
            );
        }
        for w in v["warnings"].as_array().into_iter().flatten() {
            eprintln!("note: {}", w["message"].as_str().unwrap_or_default());
        }
    });
    Ok(())
}

/// The text table of `posts uploads`, and whether a row is of a ledger no
/// profile has: each then says which one.
pub fn upload_rows(v: &Value) -> (Vec<Value>, bool) {
    let items = || v["items"].as_array().into_iter().flatten();
    let any_lost = items().any(|e| e["ownerless"] == true);
    let rows: Vec<Value> = items()
        .map(|e| {
            let mut row = json!({
                "sha256": e["sha256"].as_str().map(|s| &s[..12.min(s.len())]),
                "status": e["status"],
                "video_id": e["video_id"],
                "started": e["started_at"],
                "title": crate::comments::one_line(e["title"].as_str().unwrap_or_default(), 40),
            });
            if any_lost {
                row["storage_name"] = json!(e["storage_name"].as_str().unwrap_or(""));
            }
            row
        })
        .collect();
    (rows, any_lost)
}

/// The profile's ledger as `upload-list/v1`. Beside it what `posts create`
/// refuses from a ledger no profile has: only what names this profile's
/// channel, marked `ownerless` with its `storage_name` and `channel_id`.
/// Whoever asks after a refusal finds the post.
pub fn uploads_doc(ctx: &Ctx) -> Result<Value, CliError> {
    let cfg = ctx.config()?;
    let prof = ctx.unchanged(&cfg)?;
    let (entries, bad) = ledger::all(ctx.vault.as_ref(), &prof.uploads)?;
    let mut entries: Vec<(Option<String>, Entry)> =
        entries.into_iter().map(|e| (None, e)).collect();
    let mut problems = Vec::new();
    if let Some(channel) = cfg.channel_of(&prof.name)? {
        let mut lost = ownerless(ctx, &cfg, None);
        problems = lost.problems;
        // A posted one before one only begun, as `posts create` refuses them.
        lost.entries.sort_by_key(|(_, e)| e.video_id.is_none());
        for (storage, e) in lost.entries {
            let known = entries.iter().any(|(_, own)| own.sha256 == e.sha256);
            if !known && e.channel.as_deref() == Some(channel.id.as_str()) {
                entries.push((Some(storage), e));
            }
        }
    }
    let items: Vec<Value> = entries
        .iter()
        .map(|(storage, e)| {
            let mut v = json!({
                "sha256": e.sha256,
                "size": e.size,
                "title": e.title,
                "status": if e.video_id.is_some() { "posted" } else if e.session.is_some() { "open" } else { "not_started" },
                "started_at": e.started_at,
            });
            if let Some(id) = &e.video_id {
                v["video_id"] = json!(id);
                v["url"] = json!(google::watch_url(id, false));
            }
            if let Some(f) = &e.finished_at {
                v["finished_at"] = json!(f);
            }
            if let Some(s) = storage {
                v["ownerless"] = true.into();
                v["storage_name"] = json!(s);
                v["channel_id"] = json!(e.channel);
            }
            v
        })
        .collect();
    let mut page = Paged::new("upload", items);
    for sha in bad {
        page.warn(
            "unreadable",
            format!(
                "the entry {sha} does not read; `{}` removes it",
                ctx.profile()?.command(&format!("posts forget {sha}"))
            ),
        );
    }
    if !problems.is_empty() {
        page.warn("incomplete", unread(&problems));
    }
    to_json(&page)
}

/// The entries of ledgers no profile of `cfg` has.
fn ownerless(ctx: &Ctx, cfg: &Config, sha: Option<&str>) -> ledger::Ownerless {
    let mut used = Vec::new();
    let mut damaged = Vec::new();
    for n in cfg.profiles.names() {
        match super::ProfileUse::of(&cfg.profiles, n.clone()) {
            Ok(p) => used.push(p.uploads),
            // Its ledger may be one of those found.
            Err(e) => damaged.push(e.message().to_string()),
        }
    }
    let mut found = ledger::ownerless(ctx.vault.as_ref(), &used, sha);
    found.problems.extend(damaged);
    found
}

fn unread(problems: &[String]) -> String {
    format!(
        "not every upload ledger could be looked at, so a post they hold is not known: {}",
        problems.join("; ")
    )
}

/// Refuse a file that a ledger no profile has says went to this channel, as
/// after the config was lost or made anew: the same post, whoever the ledger
/// was. One that does not name its channel may be another account's, so it is
/// only said; so is what could not be read. Also with `--quiet`, as a post
/// cannot be taken back. Returns the uploads it said so of. With `open` the
/// profile has an upload of the file open itself, so nothing is refused.
fn refuse_repeat(
    ctx: &Ctx,
    sha: &str,
    channel: &str,
    file: &Path,
    open: bool,
) -> Result<Vec<Value>, CliError> {
    let mut lost = ownerless(ctx, &ctx.config()?, Some(sha));
    lost.entries
        .retain(|(_, e)| e.video_id.is_some() || e.session.is_some());
    let what = |storage: &str, e: &Entry| {
        let when = e.finished_at.as_deref().unwrap_or(&e.started_at);
        let what = match &e.video_id {
            Some(id) => format!(
                "was already posted as {} on {when}",
                google::watch_url(id, false)
            ),
            None => format!("began to upload on {when} and did not finish"),
        };
        format!(
            "{} {what}, says the upload ledger kept under `{storage}`, which this config lost \
             track of",
            file.display()
        )
    };
    let how = |storage: &str, flag: &str| -> Result<String, CliError> {
        Ok(format!(
            "`{}` takes that ledger over (README, \"A lost config\")",
            ctx.profile()?
                .command(&format!("posts recover {storage}{flag}"))
        ))
    };
    let same = |e: &Entry| e.channel.as_deref() == Some(channel);
    // One that was posted before one only begun.
    lost.entries.sort_by_key(|(_, e)| e.video_id.is_none());
    let certain = lost.entries.iter().find(|(_, e)| same(e) && !open);
    if let Some((storage, e)) = certain {
        let refused = CliError::Usage(what(storage, e)).with_remedy(format!(
            "{}; give --again to post the file anyway",
            how(storage, "")?
        ));
        return Err(refused.because(match &e.video_id {
            Some(_) => ledger::ALREADY_POSTED,
            None => ledger::UPLOAD_UNFINISHED,
        }));
    }
    let mut doubts = Vec::new();
    for (storage, e) in lost.entries.iter().filter(|(_, e)| e.channel.is_none()) {
        let mut doubt = json!({ "storage_name": storage });
        if let Some(id) = &e.video_id {
            doubt["video_id"] = json!(id);
        }
        doubts.push(doubt);
        eprintln!(
            "warning: {}. It does not say to which channel. If it was this one, {}",
            what(storage, e),
            how(storage, " --include-no-channel")?
        );
    }
    if !lost.problems.is_empty() {
        eprintln!("warning: {}", unread(&lost.problems));
    }
    Ok(doubts)
}

fn recover(ctx: &Ctx, from: &str, include_no_channel: bool) -> Result<(), CliError> {
    let doc = recover_doc(ctx, from, include_no_channel)?;
    output::emit(ctx.json(), "upload-ledger-recovered", doc, |v| {
        let from = v["storage_name"].as_str().unwrap_or("-");
        println!(
            "Took {} entries from `{from}` into the upload ledger of `{}`. The ones there stay \
             as they were.",
            v["added"],
            v["profile"].as_str().unwrap_or("-")
        );
        if v["other_channel"] != 0 {
            println!(
                "{} are another channel's and were left.",
                v["other_channel"]
            );
        }
        if v["no_channel"] != 0 {
            println!(
                "{} do not name their channel and were left; --include-no-channel takes them, if \
                 that ledger was this channel's.",
                v["no_channel"]
            );
        }
    });
    Ok(())
}

/// Add the entries of the ledger kept under `from`, which no profile has, to
/// this profile's, when they are of its channel: another one's would refuse
/// files this channel never had, and an open upload among them would go to
/// that channel. With `include_no_channel` also those that name none, without
/// their open uploads. The profile's own entry for a file stays, unless only
/// the other says the file was posted. Running it again adds nothing.
pub fn recover_doc(ctx: &Ctx, from: &str, include_no_channel: bool) -> Result<Value, CliError> {
    let theirs = match from {
        "upload" => vault::UPLOAD_PREFIX.to_string(),
        s => StorageName::parse(s)?.entry(vault::UPLOAD_PREFIX),
    };
    ctx.channel()?;
    // Reads the key first, so no Keychain dialog waits under the locks.
    ctx.vault.names()?;
    ctx.lock.hold(|| {
        ctx.update_config(|cfg| {
            let prof = ctx.unchanged(cfg)?;
            let channel = cfg.channel_of(&prof.name)?.map(|c| c.id);
            let has = |n: &ProfileName| {
                super::ProfileUse::of(&cfg.profiles, n.clone()).is_ok_and(|p| p.uploads == theirs)
            };
            if let Some(holder) = cfg.profiles.names().find(|n| has(n)) {
                return Err(CliError::Usage(format!(
                    "the upload ledger kept under `{from}` is profile `{holder}`'s"
                )));
            }
            let vault = ctx.vault.as_ref();
            let (entries, bad) = ledger::all(vault, &theirs)?;
            if entries.is_empty() && bad.is_empty() {
                return Err(
                    CliError::NotFound(format!("no upload ledger is kept under `{from}`"))
                        .with_remedy(format!("`{BIN} profiles leftovers` lists what is kept")),
                );
            }
            let (mut added, mut other, mut unnamed, mut damaged) = (0, 0, 0, 0);
            for mut e in entries {
                match &e.channel {
                    Some(c) if Some(c) == channel.as_ref() => {}
                    Some(_) => {
                        other += 1;
                        continue;
                    }
                    None if include_no_channel => e.session = None,
                    None => {
                        unnamed += 1;
                        continue;
                    }
                }
                let take = match ledger::load(vault, &prof.uploads, &e.sha256) {
                    Ok(None) => true,
                    Ok(Some(own)) => own.video_id.is_none() && e.video_id.is_some(),
                    Err(why) => {
                        damaged += 1;
                        eprintln!(
                            "warning: {}, so `{from}`'s was left out. `{}` removes it; then run \
                             this again, before `{from}` is removed",
                            why.message(),
                            prof.command(&format!("posts forget {}", e.sha256))
                        );
                        false
                    }
                };
                if take {
                    ledger::save(vault, &prof.uploads, &e)?;
                    added += 1;
                }
            }
            for sha in &bad {
                eprintln!("warning: its entry {sha} does not read and was left out");
            }
            Ok(json!({
                "profile": prof.name.as_str(),
                "storage_name": from,
                "added": added,
                "other_channel": other,
                "no_channel": unnamed,
                "unreadable": bad.len(),
                "own_unreadable": damaged,
            }))
        })
    })
}

/// The profile's ledger entry for a file. One that does not read is an error
/// naming the command that removes it.
fn ledger_entry(ctx: &Ctx, sha: &str) -> Result<Option<Entry>, CliError> {
    let prof = ctx.profile()?;
    ledger::load(ctx.vault.as_ref(), &prof.uploads, sha).map_err(|e| {
        if e.reason() == Some(ledger::UNREADABLE) {
            e.with_remedy(format!(
                "`{}` removes it",
                prof.command(&format!("posts forget {sha}"))
            ))
        } else {
            e
        }
    })
}

pub fn forget(ctx: &Ctx, sha: &str, dry_run: bool, force: bool) -> Result<(), CliError> {
    if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(CliError::Usage(format!(
            "`{sha}` is not a SHA-256 (64 hex digits; `{}` lists them)",
            ctx.profile()?.command("posts uploads")
        )));
    }
    let sha = sha.to_ascii_lowercase();
    if !dry_run {
        confirm::gate(
            &ctx.common,
            force,
            &format!(
                "Forget the upload ledger's entry {}? A later `posts create` of that file \
                 would upload it again.",
                &sha[..12]
            ),
        )?;
    }
    // An entry that does not read is still there to remove: this command is
    // the one its error names.
    let entry = match ledger_entry(ctx, &sha) {
        Ok(Some(entry)) => Some(entry),
        Ok(None) => {
            return Err(CliError::NotFound(format!(
                "the upload ledger has no entry {sha}"
            )))
        }
        Err(e) if e.reason() == Some(ledger::UNREADABLE) => None,
        Err(e) => return Err(e),
    };
    let removed = !dry_run && ledger::remove(ctx.vault.as_ref(), &ctx.profile()?.uploads, &sha)?;
    let mut doc = json!({
        "sha256": sha,
        "removed": removed,
        "dry_run": dry_run,
    });
    if let Some(entry) = &entry {
        doc["title"] = json!(entry.title);
        if let Some(id) = &entry.video_id {
            doc["video_id"] = json!(id);
        }
    }
    output::emit(ctx.json(), "upload-forget", doc, |v| {
        println!(
            "{}",
            if v["dry_run"] == true {
                "Dry run: the entry would be removed."
            } else {
                "Removed from the ledger; YouTube is unchanged."
            }
        )
    });
    Ok(())
}

fn replacement(video: &Value, channel: &str, description: &str) -> Result<Value, CliError> {
    let old = &video["snippet"];
    if old["channelId"].as_str() != Some(channel) {
        return Err(CliError::Usage(
            "Video does not belong to this channel".into(),
        ));
    }
    let mut snippet = json!({"description":description});
    for key in [
        "title",
        "categoryId",
        "tags",
        "defaultLanguage",
        "defaultAudioLanguage",
    ] {
        if let Some(value) = old.get(key) {
            snippet[key] = value.clone();
        }
    }
    if !snippet["title"].is_string() || !snippet["categoryId"].is_string() {
        return Err(CliError::Upstream("Incomplete video snippet".into()));
    }
    Ok(json!({"id":video["id"],"snippet":snippet}))
}

fn edit_display(doc: &Value) -> Value {
    let mut shown = doc.clone();
    for key in ["before", "description", "title", "previous_title"] {
        if let Some(text) = doc[key].as_str() {
            shown[key] = Value::String(format!("{text:?}"));
        }
    }
    shown
}

#[test]
fn terminal_preview_keeps_controls_out_of_both_descriptions() {
    let value = json!({"before":"old\u{1b}","description":"new\u{1b}"});
    let shown = edit_display(&value);
    for key in ["before", "description"] {
        assert!(!shown[key].as_str().unwrap().contains('\u{1b}'));
        assert!(value[key].as_str().unwrap().contains('\u{1b}'));
    }
}

fn edit_prompt(id: &str, channel: &str, title: Option<&str>, description: Option<&str>) -> String {
    let mut prompt = format!("Edit video {id} on channel {channel}");
    if let Some(t) = title {
        prompt.push_str(&format!(" with title {t:?}"));
    }
    if let Some(d) = description {
        prompt.push_str(&format!(" with description {d:?}"));
    }
    prompt
}

#[test]
fn preview_escapes_control_characters() {
    let prompt = edit_prompt("video", "channel", None, Some("First\nSecond\u{1b}"));
    assert!(prompt.contains(r"First\nSecond\u{1b}"));
}

fn saved_description(video: &Value) -> &str {
    video["snippet"]["description"].as_str().unwrap_or_default()
}

pub fn edit<T: Transport>(
    ctx: &Ctx,
    id: &str,
    description: &str,
    dry_run: bool,
    force: bool,
    t: &T,
) -> Result<Value, CliError> {
    edit_fields(ctx, id, None, Some(description), dry_run, force, t)
}

// Share the lock across profiles and config overrides, independently of
// the token lock a request may need while the edit is in progress.
pub(super) fn video_lock(
    ctx: &Ctx,
    channel: &str,
    id: &str,
) -> Result<pk_cli_core::lock_file::Held, CliError> {
    let key = ledger::sha256_text(&format!("{channel}/{id}"));
    edit_lock(ctx, &format!("video-{key}.lock"), "video")
}

pub(super) fn edit_lock(
    ctx: &Ctx,
    file: &str,
    what: &str,
) -> Result<pk_cli_core::lock_file::Held, CliError> {
    use pk_cli_core::lock_file::{acquire, Refused};
    use std::time::Duration;
    let path = ctx.lock.path().with_file_name(file);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| CliError::Other(format!("Cannot prepare the {what} edit lock: {e}")))?;
    }
    acquire(
        &path,
        Duration::from_secs(75),
        Duration::from_millis(100),
        || {},
    )
    .map_err(|reason| match reason {
        Refused::Held => CliError::Upstream(format!(
            "Another {what} edit is still running. Retry after it finishes"
        )),
        Refused::Broken { step, error } => {
            CliError::Other(format!("Error {step} the {what} edit lock: {error}"))
        }
    })
}

pub fn edit_fields<T: Transport>(
    ctx: &Ctx,
    id: &str,
    title: Option<&str>,
    description: Option<&str>,
    dry_run: bool,
    force: bool,
    t: &T,
) -> Result<Value, CliError> {
    check_id("video", id)?;
    if title.is_none() && description.is_none() {
        return Err(CliError::Usage("Give --title or --description".into()));
    }
    let title = title.map(|t| upload::title(Some(t), "")).transpose()?;
    let title = title.as_deref();
    if description.is_some_and(|d| d.len() > 5000 || d.contains(['<', '>'])) {
        return Err(CliError::Usage(
            "Use at most 5000 bytes without angle brackets".into(),
        ));
    }
    let channel = ctx.channel()?;
    confirm::require_confirmable(
        force || dry_run,
        ctx.common.interactive(),
        "Edit the video metadata",
    )?;
    let session = ctx.session(t)?;
    let read = || {
        youtube::videos(&session, &[id.to_owned()])?
            .pop()
            .filter(|v| v["id"] == id)
            .ok_or_else(|| CliError::NotFound(format!("Missing video {id}")))
    };
    let video = read()?;
    let current_snippet = |v: &Value| replacement(v, &channel.id, saved_description(v));
    let original = current_snippet(&video)?;
    let before = &video["snippet"]["description"];
    let old_title = &video["snippet"]["title"];
    let changed = description.is_some_and(|d| saved_description(&video) != d)
        || title.is_some_and(|t| old_title != t);
    let mut final_description = saved_description(&video).to_owned();
    if changed && !dry_run {
        confirm::confirm(force, &edit_prompt(id, &channel.id, title, description))?;
        ctx.check_channel(
            &youtube::channel_info(&youtube::my_channel_item(&session)?)?.id,
            &channel.id,
        )?;
        let _lock = video_lock(ctx, &channel.id, id)?;
        // Refresh untouched fields after confirmation. Refuse to overwrite a
        // competing change to either field the caller actually supplied.
        let mut body = current_snippet(&read()?)?;
        for (key, value) in [("title", title), ("description", description)] {
            if let Some(text) = value {
                if body["snippet"][key] != original["snippet"][key] {
                    return Err(CliError::Usage(format!(
                        "The {key} changed. Preview it again before editing"
                    )));
                }
                body["snippet"][key] = json!(text);
            }
        }
        if let Err(e) = session.write("PUT", "videos", &[("part", "snippet".into())], &body) {
            if !super::channel::may_have_landed(&e) {
                return Err(e);
            }
        }
        let mut verified = false;
        for wait in std::iter::once(0).chain(super::channel::READ_BACK_WAITS) {
            if wait > 0 {
                (ctx.sleep)(std::time::Duration::from_secs(wait));
            }
            match read() {
                Ok(after) if current_snippet(&after).as_ref().ok() == Some(&body) => {
                    final_description = saved_description(&after).to_owned();
                    verified = true;
                    break;
                }
                Err(e) if !super::channel::may_have_landed(&e) => break,
                _ => {}
            }
        }
        if !verified {
            let inspect = ctx.profile()?.command(&format!("posts get {id} --json"));
            return Err(CliError::Upstream(format!(
                "Could not verify the update. Run `{inspect}` before retrying"
            )));
        }
    }
    let mut result = json!({"id":id,"description":final_description,"dry_run":dry_run,"changed":changed,"verified":!dry_run});
    if let Some(d) = description {
        result["description"] = json!(d);
        if let Some(old) = before.as_str() {
            result["before"] = old.into();
        }
    }
    if let Some(t) = title {
        result["title"] = json!(t);
        result["previous_title"] = old_title.clone();
    }
    Ok(result)
}

#[test]
fn edit_preserves_writable_metadata_only() {
    let video = json!({"id":"sample","snippet":{"channelId":"ours","title":"Title","categoryId":"22","tags":["sample"],"defaultLanguage":"en","localized":{},"description":"old"}});
    assert!(replacement(&video, "other", "new").is_err());
    assert_eq!(
        replacement(&video, "ours", "new").unwrap(),
        json!({"id":"sample","snippet":{"title":"Title","categoryId":"22","tags":["sample"],"defaultLanguage":"en","description":"new"}})
    );
}
