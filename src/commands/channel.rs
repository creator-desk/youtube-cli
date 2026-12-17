//! `youtube channel [show|set]`, `youtube accounts list` and `youtube
//! categories`.

use std::time::Duration;

use pk_cli_core::list::Paged;
use pk_cli_core::transport::Transport;
use pk_cli_core::{confirm, output, CliError};
use serde_json::{json, Value};

use super::{exit_after_document, to_json, Ctx};
use crate::branding::{self, Change, Settings};
use crate::cli::{CategoriesArgs, ChannelArgs, ChannelCmd, ChannelSetArgs};
use crate::youtube;

/// `channels.update`'s cost in units.
pub const UPDATE_UNITS: u64 = 50;

/// The waits before each read-back of an update after the first, which
/// may come before YouTube serves the new settings.
pub(super) const READ_BACK_WAITS: [u64; 2] = [2, 4];

pub fn run<T: Transport>(ctx: &Ctx, a: &ChannelArgs, t: &T) -> Result<(), CliError> {
    match &a.command {
        None | Some(ChannelCmd::Show) => channel(ctx, t),
        Some(ChannelCmd::Set(s)) => set(ctx, s, t),
    }
}

pub fn channel<T: Transport>(ctx: &Ctx, t: &T) -> Result<(), CliError> {
    ctx.channel()?;
    let s = ctx.session(t)?;
    let c = youtube::my_channel(&s)?;
    let doc = to_json(&c)?;
    output::emit(ctx.json(), "channel", doc, |v| output::kv(v, 0));
    Ok(())
}

pub fn accounts<T: Transport>(ctx: &Ctx, t: &T) -> Result<(), CliError> {
    let doc = accounts_doc(ctx, t)?;
    output::emit(ctx.json(), "account-list", doc, |v| {
        let rows: Vec<Value> = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|a| {
                json!({
                    "platform": a["platform"],
                    "name": a["name"],
                    "handle": a["handle"],
                    "followers": a["followers"],
                    "posts": a["posts"],
                    "url": a["url"],
                })
            })
            .collect();
        output::table(&rows)
    });
    Ok(())
}

pub fn categories<T: Transport>(ctx: &Ctx, a: &CategoriesArgs, t: &T) -> Result<(), CliError> {
    if a.region.len() != 2 || !a.region.chars().all(|c| c.is_ascii_alphabetic()) {
        return Err(CliError::Usage(format!(
            "--region takes a two-letter country code (US, NL), not `{}`",
            a.region
        )));
    }
    super::posts::check_language(&a.language)?;
    ctx.channel()?;
    let s = ctx.session(t)?;
    let items = youtube::categories(&s, &a.region.to_ascii_uppercase(), &a.language)?;
    let doc = to_json(&Paged::new("category", items))?;
    output::emit(ctx.json(), "category-list", doc, |v| {
        let rows: Vec<Value> = v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["assignable"] == true)
            .map(|c| json!({"id": c["id"], "title": c["title"]}))
            .collect();
        output::table(&rows);
        eprintln!("(categories a video cannot be filed under are left out; --json lists them)");
    });
    Ok(())
}

/// The signed-in channel as `account-list/v1`.
pub fn accounts_doc<T: Transport>(ctx: &Ctx, t: &T) -> Result<Value, CliError> {
    ctx.channel()?;
    let s = ctx.session(t)?;
    let c = youtube::my_channel(&s)?;
    to_json(&Paged::new("account", vec![youtube::account(&c)]))
}

pub fn set<T: Transport>(ctx: &Ctx, a: &ChannelSetArgs, t: &T) -> Result<(), CliError> {
    let (doc, failure) = set_doc(ctx, a, t)?;
    output::emit(ctx.json(), "channel-update", doc, |v| {
        print!("{}", set_text(v))
    });
    if let Some(e) = failure {
        exit_after_document(&e);
    }
    Ok(())
}

/// What `channel set` was asked to change, checked, with nothing read from
/// the Keychain or the network.
pub fn change(a: &ChannelSetArgs) -> Result<Change, CliError> {
    let description = match (&a.description, &a.description_file) {
        (Some(d), _) => Some(branding::description(d)?),
        (None, Some(p)) => Some(branding::description(&super::posts::read_text(
            p,
            "a description",
        )?)?),
        (None, None) => None,
    };
    let keywords = if a.no_keywords {
        Some(Vec::new())
    } else if a.keywords.is_empty() {
        None
    } else {
        Some(branding::keywords(&a.keywords)?)
    };
    if let Some(l) = &a.language {
        super::posts::check_language(l)?;
    }
    let c = Change {
        description,
        keywords,
        language: a.language.clone(),
    };
    if c.is_empty() {
        return Err(CliError::Usage(
            "say what to change: --description, --description-file, --keyword, --no-keywords \
             or --language"
                .into(),
        ));
    }
    Ok(c)
}

/// The question before the write, naming what changes.
fn prompt(changed: &[&str], after: &Settings, title: &str) -> String {
    let parts: Vec<String> = changed
        .iter()
        .map(|c| match *c {
            "description" => format!(
                "the description ({} characters)",
                after.description.chars().count()
            ),
            "keywords" if after.keywords.is_empty() => "the keywords (removed)".into(),
            "keywords" => format!("the keywords ({})", after.keywords.len()),
            _ => format!(
                "the default language ({})",
                after.default_language.as_deref().unwrap_or("none")
            ),
        })
        .collect();
    format!(
        "Change {} of channel {title}? {UPDATE_UNITS} units.",
        parts.join(", ")
    )
}

/// A failed write that may still have been applied: a 5xx or a lost
/// connection, with no reason YouTube gave for refusing it.
pub(super) fn may_have_landed(e: &CliError) -> bool {
    e.exit_code() == 5 && e.reason().is_none()
}

/// The change, checked, sent and read back, as `channel-update/v1`; and
/// the error to exit with once the document is out, when it was sent but
/// did not read back as sent.
///
/// Whether the question can be asked at all is settled before the Keychain
/// or the network; the question itself comes after the read, so it names
/// what changes, and a run that would change nothing asks nothing.
pub fn set_doc<T: Transport>(
    ctx: &Ctx,
    a: &ChannelSetArgs,
    t: &T,
) -> Result<(Value, Option<CliError>), CliError> {
    let change = change(a)?;
    let channel = ctx.channel()?;
    if !a.dry_run {
        confirm::require_confirmable(
            a.force,
            ctx.common.interactive(),
            &format!("channel set changes channel {}", channel.title),
        )?;
    }
    let s = ctx.session(t)?;
    let item = youtube::my_channel_item(&s)?;
    let mut units = 1;
    let info = youtube::channel_info(&item)?;
    ctx.check_channel(&info.id, &channel.id)?;
    let before = Settings::read(&item);
    let after = change.apply(&before);
    let changed = branding::changed(&before, &after);
    let mut doc = json!({
        "channel_id": info.id,
        "title": info.title,
        "url": info.url,
        "dry_run": a.dry_run,
        "changed": changed,
        "before": to_json(&before)?,
        "after": to_json(&after)?,
        "kept": branding::kept(&item),
    });
    if changed.is_empty() || a.dry_run {
        doc["status"] = json!(if changed.is_empty() {
            "unchanged"
        } else {
            "dry_run"
        });
        doc["units"] = json!(units);
        return Ok((doc, None));
    }
    confirm::confirm(a.force, &prompt(&changed, &after, &info.title))?;

    let body = branding::body(&info.id, &item, &after);
    let write_failed = match youtube::update_branding(&s, &body) {
        Ok(_) => None,
        Err(e) if may_have_landed(&e) => Some(e),
        Err(e) => return Err(e),
    };
    units += UPDATE_UNITS;
    // The read-back, a little later when YouTube still serves the old
    // settings; also after a write that failed in a way that may have
    // landed, to say which it was.
    let mut read: Option<(Settings, Vec<String>, Value)> = None;
    let mut read_failed = None;
    for wait in std::iter::once(0).chain(READ_BACK_WAITS) {
        if wait > 0 {
            (ctx.sleep)(Duration::from_secs(wait));
        }
        units += 1;
        match youtube::my_channel_item(&s) {
            Ok(back) => {
                let got = Settings::read(&back);
                let mut differ = branding::mismatched(&body, &back);
                for c in branding::changed(&got, &after) {
                    if !differ.iter().any(|d| branding::member(c) == d) {
                        differ.push(branding::member(c).into());
                    }
                }
                let done = differ.is_empty();
                read = Some((got, differ, back));
                if done {
                    break;
                }
            }
            Err(e) => {
                read_failed = Some(e);
                break;
            }
        }
    }
    let verified = read.as_ref().is_some_and(|(_, d, _)| d.is_empty());
    doc["units"] = json!(units);
    if let (Some(e), false) = (&write_failed, verified) {
        if read.as_ref().is_some_and(|(got, _, _)| *got == before) {
            // It reads as it was: the write did not land.
            return Err(CliError::Upstream(e.message().to_string()).with_remedy(
                "the channel reads back as it was, so nothing changed; run it again",
            ));
        }
    }
    doc["status"] = json!("updated");
    doc["verified"] = json!(verified);
    if let Some(e) = &write_failed {
        doc["write_error"] = json!(e.message());
        if verified {
            eprintln!(
                "warning: YouTube's answer to the change failed ({}), but the channel reads \
                 back as sent",
                e.message()
            );
        }
    }
    if verified {
        return Ok((doc, None));
    }
    let e = match (read_failed, read) {
        (Some(e), _) => CliError::Upstream(format!(
            "the change was sent, but reading the channel back failed: {}",
            e.message()
        )),
        (None, Some((got, differ, back))) => {
            doc["read_back"] = to_json(&got)?;
            let sent = &body["brandingSettings"]["channel"];
            let read = &back["brandingSettings"]["channel"];
            // Each side's value, left out where the setting is absent:
            // the output contract has no `null` here.
            doc["mismatched"] = differ
                .iter()
                .map(|m| {
                    let mut side = serde_json::Map::new();
                    for (name, from) in [("sent", sent), ("read", read)] {
                        if let Some(v) = from.get(m.as_str()).filter(|v| !v.is_null()) {
                            side.insert(name.into(), v.clone());
                        }
                    }
                    (m.clone(), Value::Object(side))
                })
                .collect::<serde_json::Map<_, _>>()
                .into();
            CliError::Upstream(format!(
                "the change was sent, but the channel reads back with a different {}",
                differ.join(", ")
            ))
        }
        (None, None) => CliError::Upstream("the channel did not read back".into()),
    }
    .with_remedy(format!(
        "`mismatched` in --json gives what was sent and what reads back for each setting \
         that differs; `{}` shows the description and keywords now",
        ctx.profile()?.command("channel")
    ));
    Ok((doc, Some(e)))
}

/// The human view of a `channel-update/v1` document.
pub fn set_text(v: &Value) -> String {
    use std::fmt::Write;
    let title = v["title"].as_str().unwrap_or("-");
    let changed: Vec<&str> = v["changed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let named = changed.join(", ").replace('_', " ");
    let mut out = String::new();
    match v["status"].as_str() {
        Some("unchanged") => {
            let _ = writeln!(out, "{title} already has these settings. Nothing was sent.");
            return out;
        }
        Some("dry_run") => {
            let _ = writeln!(
                out,
                "Dry run: would change the {named} of {title}. Nothing was sent."
            );
        }
        _ if v["verified"] == true => {
            let _ = writeln!(
                out,
                "Changed the {named} of {title}, and read it back as sent."
            );
        }
        _ => {
            let _ = writeln!(
                out,
                "Sent the change to the {named} of {title}, but it did not read back as sent."
            );
        }
    }
    let (before, after) = (&v["before"], &v["after"]);
    if changed.contains(&"description") {
        let d = after["description"].as_str().unwrap_or_default();
        let _ = writeln!(
            out,
            "Description, {} characters (was {}):",
            d.chars().count(),
            before["description"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .count()
        );
        for line in d.lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
    if changed.contains(&"keywords") {
        let list = |k: &Value| {
            let k: Vec<&str> = k
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if k.is_empty() {
                "none".to_string()
            } else {
                k.join(", ")
            }
        };
        let _ = writeln!(
            out,
            "Keywords: {} (was {})",
            list(&after["keywords"]),
            list(&before["keywords"])
        );
    }
    if changed.contains(&"default_language") {
        let was = before["default_language"].as_str().unwrap_or("none");
        let now = after["default_language"].as_str().unwrap_or("none");
        let _ = writeln!(out, "Default language: {now} (was {was})");
        if before["default_language"].is_null() {
            let _ = writeln!(
                out,
                "  YouTube sets en when a change names no language; --language sets another."
            );
        }
    }
    let kept: Vec<&str> = v["kept"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !kept.is_empty() {
        let _ = writeln!(out, "Kept as they are: {}", kept.join(", "));
    }
    if v["status"] == "dry_run" {
        let _ = writeln!(
            out,
            "Sending it costs {UPDATE_UNITS} units, and about 2 to read before and after."
        );
    } else if let Some(u) = v["url"].as_str() {
        let _ = writeln!(out, "{u}");
    }
    out
}
