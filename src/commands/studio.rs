//! Owner checks from the Data API. A successful transcode says nothing
//! about Content ID or how the final player sounds.
use std::path::Path;

use pk_cli_core::{output, transport::Transport, CliError};
use serde_json::{json, Value};

use super::{posts, Ctx};
use crate::{cli::StudioCmd, google, ledger, youtube};

pub fn run<T: Transport>(ctx: &Ctx, cmd: &StudioCmd, t: &T) -> Result<(), CliError> {
    let (schema, doc) = match cmd {
        StudioCmd::Channel => ("studio-channel", channel_doc(ctx, t)?),
        StudioCmd::Check { id, draft, open } => {
            let mut doc = check_doc(ctx, id, draft.as_deref(), t)?;
            if *open {
                let url = doc["studio_url"].as_str().expect("constructed Studio URL");
                if !(ctx.open)(url) {
                    return Err(CliError::Other(format!("Open {url} in a browser")));
                }
                doc["browser_opened"] = json!(true);
            }
            ("studio-check", doc)
        }
    };
    output::emit(ctx.json(), schema, doc, |v| output::kv(v, 0));
    Ok(())
}

fn compact(mut value: Value) -> Value {
    if let Some(fields) = value.as_object_mut() {
        fields.retain(|_, v| !v.is_null() && !v.as_object().is_some_and(|o| o.is_empty()));
    }
    value
}

pub fn channel_doc<T: Transport>(ctx: &Ctx, t: &T) -> Result<Value, CliError> {
    let channel = ctx.channel()?;
    let s = ctx.session(t)?;
    let resource = youtube::channel_parts(&s, "id,snippet,status")?;
    let id = resource["id"]
        .as_str()
        .ok_or_else(|| CliError::Upstream("Missing channel ID".into()))?;
    ctx.check_channel(id, &channel.id)?;
    let access = &resource["status"]["longUploadsStatus"];
    Ok(compact(json!({
        "channel_id": id,
        "title": resource["snippet"]["title"],
        "long_uploads_status": access,
        "can_upload_over_15_minutes": match access.as_str() {
            Some("allowed") => Some(true),
            Some("eligible" | "disallowed") => Some(false),
            _ => None,
        },
        "verification_url": (access == "eligible").then_some("https://www.youtube.com/verify"),
        "studio_url": format!("https://studio.youtube.com/channel/{id}"),
    })))
}

// The dry run contains a local path. Never follow it. Hash only the
// metadata that posts create fingerprints when it starts the upload.
fn saved_request(path: &Path) -> Result<Value, CliError> {
    let text = posts::read_text(path, "an upload draft")?;
    let invalid = || CliError::Usage("Expected a YouTube post-create/v1 JSON dry run".into());
    let mut doc: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    if doc["schema"] != "post-create/v1"
        || doc["platform"] != "youtube"
        || doc["dry_run"] != true
        || !doc["request"]["status"]["containsSyntheticMedia"].is_boolean()
    {
        return Err(invalid());
    }
    Ok(doc["request"].take())
}

fn evidence(ctx: &Ctx, id: &str, channel: &str, request: &Value) -> Result<Value, CliError> {
    let profile = ctx.unchanged(&ctx.config()?)?;
    let (entries, unreadable) = ledger::all(ctx.vault.as_ref(), &profile.uploads)?;
    let digest = ledger::sha256_text(&request.to_string());
    let saved = entries.iter().find(|e| {
        e.video_id.as_deref() == Some(id)
            && e.channel.as_deref() == Some(channel)
            && e.finished_at.is_some()
    });
    let result = match saved.and_then(|e| e.details.as_deref()) {
        Some(hash) if hash == digest => "matched",
        Some(_) => "mismatch",
        None if !unreadable.is_empty() => "ledger_incomplete",
        None => "unavailable",
    };
    Ok(compact(json!({
        "metadata_digest": result,
        "synthetic_media_submitted": (result == "matched").then_some(&request["status"]["containsSyntheticMedia"]),
    })))
}

pub fn check_doc<T: Transport>(
    ctx: &Ctx,
    id: &str,
    draft: Option<&Path>,
    t: &T,
) -> Result<Value, CliError> {
    if id.len() != 11
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(CliError::Usage("Use the 11-character video ID".into()));
    }
    let request = draft.map(saved_request).transpose()?;
    let channel = ctx.channel()?;
    let session = ctx.session_as(t, &channel)?;
    let response = session.get(
        "videos",
        &[
            ("id", id.to_string()),
            (
                "part",
                "snippet,status,processingDetails,suggestions,fileDetails,contentDetails".into(),
            ),
        ],
    )?;
    let v = &response["items"][0];
    if v["id"] != id || v["snippet"]["channelId"] != channel.id {
        return Err(CliError::NotFound(format!("No video {id} on this channel")));
    }
    let s = &v["status"];
    let p = &v["processingDetails"];
    let media = &v["fileDetails"];
    let stream = &media["videoStreams"][0];
    let proof = request
        .as_ref()
        .map(|r| evidence(ctx, id, &channel.id, r))
        .transpose()?;
    let progress = &p["processingProgress"];
    let mut report = compact(json!({
        "id":id, "channel_id":channel.id, "title":v["snippet"]["title"],
        "visibility":s["privacyStatus"], "scheduled_at":s["publishAt"],
        "made_for_kids":s["madeForKids"], "self_declared_made_for_kids":s["selfDeclaredMadeForKids"],
        "upload_status":s["uploadStatus"], "failure_reason":s["failureReason"],
        "rejection_reason":s["rejectionReason"],
        "processing_status":p["processingStatus"], "processing_failure":p["processingFailureReason"],
        "processing_progress":compact(json!({
          "parts_total":youtube::count(&progress["partsTotal"]),
          "parts_processed":youtube::count(&progress["partsProcessed"]),
          "time_left_ms":youtube::count(&progress["timeLeftMs"]),
        })),
        "processing_errors":v["suggestions"]["processingErrors"],
        "processing_warnings":v["suggestions"]["processingWarnings"],
        "duration":v["contentDetails"]["duration"], "definition":v["contentDetails"]["definition"],
        "region_restriction":v["contentDetails"]["regionRestriction"],
        "source": compact(json!({
            "width":stream["widthPixels"], "height":stream["heightPixels"],
            "audio_channels":media["audioStreams"][0]["channelCount"],
            "bytes":youtube::count(&media["fileSize"]),
        })),
        "manual_checks":["Copyright claims in Studio under Restrictions","Current altered or synthetic content disclosure","Player quality and sound"],
        "studio_url":format!("https://studio.youtube.com/video/{id}/edit"),
        "watch_url":google::watch_url(id,false),
    }));
    report["upload_evidence"] = json!(proof);
    Ok(report)
}
