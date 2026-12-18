//! Prepare an existing private upload without re-uploading the video.
use std::{io::Read, path::Path, time::Duration};

use jiff::Timestamp;
use pk_cli_core::{
    confirm,
    transport::{HttpRequest, Transport},
    CliError,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{
    channel::{may_have_landed, READ_BACK_WAITS},
    pending::Pending,
    posts::video_lock,
    Ctx,
};
use crate::{
    session::{parse, Session},
    upload, youtube,
};

fn validate(id: &str) -> Result<(), CliError> {
    if id.len() != 11
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        return Err(CliError::Usage("Use the 11-character video ID".into()));
    }
    Ok(())
}

fn private<T: Transport>(s: &Session<'_, T>, channel: &str, id: &str) -> Result<Value, CliError> {
    let v = youtube::videos(s, &[id.to_owned()])?
        .pop()
        .filter(|v| v["id"] == id && v["snippet"]["channelId"] == channel)
        .ok_or_else(|| CliError::NotFound(format!("No video {id} on this channel")))?;
    if v["status"]["privacyStatus"] != "private" || v["status"]["uploadStatus"] != "processed" {
        return Err(CliError::Usage("Choose a processed private video".into()));
    }
    Ok(v["status"].clone())
}

fn same_time(status: &Value, at: &str) -> Result<bool, CliError> {
    let Some(existing) = status.get("publishAt") else {
        return Ok(false);
    };
    if existing
        .as_str()
        .and_then(|s| s.parse::<Timestamp>().ok())
        .is_some_and(|t| t.to_string() == at)
    {
        return Ok(true);
    }
    Err(CliError::Usage(
        "This video already has another release time. Check Studio".into(),
    ))
}

// Omitted license, embedding and stats would reset on videos.update.
// YouTube preserves the audience and synthetic media declarations on omission.
fn replacement(status: &Value, at: &str) -> Result<Value, CliError> {
    if !status["license"].is_string()
        || !status["embeddable"].is_boolean()
        || !status["publicStatsViewable"].is_boolean()
    {
        return Err(CliError::Upstream(
            "Incomplete video settings. Check Studio".into(),
        ));
    }
    Ok(
        json!({"privacyStatus":"private","publishAt":at,"license":status["license"],
        "embeddable":status["embeddable"],"publicStatsViewable":status["publicStatsViewable"]}),
    )
}

fn schedule_time_error() -> CliError {
    CliError::Usage("Choose a release time at least a minute in the future".into())
        .with_remedy("Choose a later time or manage immediate publication in YouTube Studio")
}

fn check_lead(at: Timestamp, now: Timestamp) -> Result<(), CliError> {
    if at < now + jiff::SignedDuration::from_secs(60) {
        return Err(schedule_time_error());
    }
    Ok(())
}

pub fn schedule<T: Transport>(
    ctx: &Ctx,
    id: &str,
    given: &str,
    dry_run: bool,
    force: bool,
    t: &T,
) -> Result<Value, CliError> {
    validate(id)?;
    let zone = ctx.config()?.zone()?;
    let parsed = upload::parse_time(given, &zone)?;
    let target = parsed.round(jiff::Unit::Second).unwrap_or(parsed);
    let deadline = parsed.min(target);
    if deadline <= (ctx.now)() {
        return Err(schedule_time_error());
    }
    let at = target.to_string();
    let channel = ctx.channel()?;
    confirm::require_confirmable(
        force || dry_run,
        ctx.common.interactive(),
        "Schedule a public release",
    )?;
    let s = ctx.session_as(t, &channel)?;
    let read = || private(&s, &channel.id, id);
    let original = read()?;
    let status = replacement(&original, &at)?;
    let mut changed = !same_time(&original, &at)?;
    let intent = json!([status, original["selfDeclaredMadeForKids"]]);
    let marker = Pending::schedule(ctx, &channel.id, id, &intent.to_string());
    if dry_run {
        marker.check(!changed)?;
        if changed {
            check_lead(deadline, (ctx.now)())?;
        }
    } else {
        if changed {
            marker.check(false)?;
            check_lead(deadline, (ctx.now)())?;
            confirm::confirm(
                force,
                &format!("Publish {id} on channel {} at {at}?", channel.id),
            )?;
        }
        let _lock = video_lock(ctx, &channel.id, id)?;
        let mut update = || {
            let current = read()?;
            if same_time(&current, &at)? {
                let readback = json!([
                    replacement(&current, &at)?,
                    current["selfDeclaredMadeForKids"]
                ]);
                if readback != intent {
                    return Err(CliError::Usage(
                        "Video settings changed. Check Studio".into(),
                    ));
                }
                marker.check(true)?;
                changed = false;
                return marker.clear();
            }
            marker.check(false)?;
            if !changed || current != original {
                return Err(CliError::Usage(
                    "Video settings changed. Preview again".into(),
                ));
            }
            // Confirmation, lock contention and reads can outlive a short lead time.

            let body = json!({"id":id,"status":status});
            marker.reserve()?;
            if let Err(e) = check_lead(deadline, (ctx.now)()) {
                marker.clear()?;
                return Err(e);
            }
            if let Err(e) = s.write("PUT", "videos", &[("part", "status".into())], &body) {
                if !may_have_landed(&e) {
                    marker.clear()?;
                    return Err(e);
                }
            }
            for wait in std::iter::once(0).chain(READ_BACK_WAITS) {
                if wait > 0 {
                    (ctx.sleep)(Duration::from_secs(wait));
                }
                match read() {
                    Ok(v)
                        if same_time(&v, &at).unwrap_or(false)
                            && replacement(&v, &at).ok().as_ref() == Some(&status)
                            && v["selfDeclaredMadeForKids"]
                                == original["selfDeclaredMadeForKids"] =>
                    {
                        return marker.clear()
                    }
                    Err(e) if !may_have_landed(&e) => break,
                    _ => {}
                }
            }
            Err(marker.uncertain())
        };
        update()?;
    }
    Ok(
        json!({"id":id,"channel_id":channel.id,"scheduled_at":at,"changed":changed,"dry_run":dry_run,"verified":!dry_run}),
    )
}

fn cover(path: &Path) -> Result<(Vec<u8>, &'static str), CliError> {
    const LIMIT: u64 = 50 * 1024 * 1024;
    if !path.is_file() {
        return Err(CliError::Usage("Choose a regular image file".into()));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|e| CliError::Usage(format!("Cannot read thumbnail: {e}")))?;
    if bytes.len() as u64 > LIMIT {
        return Err(CliError::Usage("Use a thumbnail up to 50 MiB".into()));
    }
    let mime = if bytes.starts_with(b"\xff\xd8\xff") && bytes.ends_with(b"\xff\xd9") {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.ends_with(b"IEND\xaeB`\x82") {
        "image/png"
    } else {
        return Err(CliError::Usage("Use a JPEG or PNG thumbnail".into()));
    };
    Ok((bytes, mime))
}

pub fn thumbnail<T: Transport>(
    ctx: &Ctx,
    id: &str,
    path: &Path,
    dry_run: bool,
    force: bool,
    t: &T,
) -> Result<Value, CliError> {
    validate(id)?;
    let (image, mime) = cover(path)?;
    let digest: String = Sha256::digest(&image)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let channel = ctx.channel()?;
    confirm::require_confirmable(
        force || dry_run,
        ctx.common.interactive(),
        "Replace the video thumbnail",
    )?;
    let s = ctx.session_as(t, &channel)?;
    let read = || private(&s, &channel.id, id);
    let original = read()?;
    if !dry_run {
        confirm::confirm(
            force,
            &format!(
                "Replace the thumbnail for {id} on channel {} with {:?}?",
                channel.id, path
            ),
        )?;
        let _lock = video_lock(ctx, &channel.id, id)?;
        if read()? != original {
            return Err(CliError::Usage(
                "Video settings changed. Preview again".into(),
            ));
        }
        let url = format!("{}/thumbnails/set", s.upload_base.trim_end_matches('/'));
        let result = s
            .send(false, || {
                HttpRequest::new("POST", url.clone())
                    .query(&[("videoId", id.to_owned()), ("uploadType", "media".into())])
                    .header("Content-Type", mime)
                    .bytes(image.clone())
            })
            .and_then(|response| parse(&response))
            .map_err(|e| {
                if may_have_landed(&e) {
                    e.with_remedy("Thumbnail may have changed. Inspect Studio before retrying")
                } else {
                    e
                }
            })?;
        if !result["items"][0]
            .as_object()
            .is_some_and(|sizes| sizes.values().any(|v| v["url"].is_string()))
        {
            return Err(CliError::Upstream(
                "Thumbnail may have changed. Inspect Studio before retrying".into(),
            ));
        }
    }
    Ok(
        json!({"id":id,"channel_id":channel.id,"sha256":digest,"bytes":image.len(),"content_type":mime,"dry_run":dry_run,"accepted":!dry_run}),
    )
}
