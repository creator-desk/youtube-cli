//! `youtube comments list|unanswered|reply`. Comments are other people's
//! words: shown and answered, never acted on.

use std::collections::{BTreeMap, BTreeSet};

use pk_cli_core::list::Paged;
use pk_cli_core::transport::Transport;
use pk_cli_core::{confirm, output, CliError, Reason};
use pk_cli_social::{CommentReply, FailedPost, Post, Waiting};
use serde_json::{json, Value};

use super::{check_id, to_json, transport, Ctx, ProfileUse};
use crate::cli::{CommentsCmd, CommentsListArgs, ReplyArgs};
use crate::comments::{self, one_line};
use crate::google;
use crate::session::{Session, COMMENTS_DISABLED};
use crate::youtube::{self, Comment, ThreadScope, PLATFORM};

/// A reply this channel already sent with the same text.
pub const DUPLICATE_REPLY: Reason = Reason::Provider("duplicate_reply");

pub fn run(ctx: &Ctx, cmd: &CommentsCmd) -> Result<(), CliError> {
    match cmd {
        CommentsCmd::List(a) => list(ctx, a, &transport()?),
        CommentsCmd::Unanswered => unanswered(ctx, &transport()?),
        CommentsCmd::Reply(a) => reply(ctx, a, &transport()?),
    }
}

/// A video whose thread's replies did not read, and why.
type Failed = (String, CliError);

/// Every thread in `raw` with all its replies and the social/v1
/// `answered` marks, and the threads whose replies did not read.
fn complete<T: Transport>(
    s: &Session<'_, T>,
    raw: &[Value],
    mine: &str,
) -> Result<(Vec<Comment>, Vec<Failed>), CliError> {
    let mut out = Vec::new();
    let mut failed = Vec::new();
    for (mut c, err) in youtube::complete_threads(s, raw, mine)? {
        youtube::mark_answered(&mut c);
        if let Some(e) = err {
            failed.push((c.post_id.clone(), e));
        }
        out.push(c);
    }
    Ok((out, failed))
}

pub fn list<T: Transport>(ctx: &Ctx, a: &CommentsListArgs, t: &T) -> Result<(), CliError> {
    let doc = list_doc(ctx, a, t)?;
    output::emit(ctx.json(), "comment-list", doc, |v| {
        let items = v["items"].as_array().cloned().unwrap_or_default();
        if items.is_empty() {
            println!("(no comments)");
        }
        for c in &items {
            print_comment(c, 0);
            for r in c["replies"].as_array().into_iter().flatten() {
                print_comment(r, 1);
            }
        }
        for w in v["warnings"].as_array().into_iter().flatten() {
            eprintln!("note: {}", w["message"].as_str().unwrap_or_default());
        }
    });
    Ok(())
}

/// A video's comment threads as `comment-list/v1`.
pub fn list_doc<T: Transport>(ctx: &Ctx, a: &CommentsListArgs, t: &T) -> Result<Value, CliError> {
    check_id("video", &a.post_id)?;
    if a.limit == Some(0) {
        return Err(CliError::Usage("--limit must be at least 1".into()));
    }
    let channel = ctx.channel()?;
    let s = ctx.session(t)?;
    let (raw, more) = match youtube::threads(&s, ThreadScope::Video(&a.post_id), a.held, a.limit) {
        Ok(r) => r,
        Err(e) if e.reason() == Some(COMMENTS_DISABLED) => {
            return Err(e.with_remedy("comments are off for this video (YouTube Studio)"))
        }
        Err(e) => return Err(e),
    };
    let (threads, failed) = complete(&s, &raw, &channel.id)?;
    let mut page = Paged::new("comment", threads);
    if more {
        page.warn(
            "truncated",
            format!("more threads than --limit {}", a.limit.unwrap_or_default()),
        );
    }
    for (_, e) in &failed {
        page.warn(
            "replies_cut",
            format!("a thread's replies did not read: {}", e.message()),
        );
    }
    if a.held {
        page.warn(
            "held_for_review",
            "these comments are held for review: approve or remove them in YouTube Studio",
        );
    }
    to_json(&page)
}

fn print_comment(c: &Value, depth: usize) {
    let pad = "    ".repeat(depth);
    let mut marks = Vec::new();
    if c["yours"] == true {
        marks.push("yours");
    }
    if c["held_for_review"] == true {
        marks.push("held for review");
    }
    if c["answered"] == false {
        marks.push("unanswered");
    }
    println!(
        "{pad}{} {} ({}){}",
        c["created_at"]
            .as_str()
            .map(|t| t.get(..16).unwrap_or(t))
            .unwrap_or("-"),
        one_line(c["author"].as_str().unwrap_or("-"), 40),
        c["comment_id"].as_str().unwrap_or("-"),
        if marks.is_empty() {
            String::new()
        } else {
            format!(" [{}]", marks.join(", "))
        }
    );
    println!(
        "{pad}  {}",
        one_line(c["text"].as_str().unwrap_or_default(), 300)
    );
}

pub fn unanswered<T: Transport>(ctx: &Ctx, t: &T) -> Result<(), CliError> {
    let doc = unanswered_doc(ctx, t)?;
    let profile = ctx.profile()?;
    output::emit(ctx.json(), "comment-unanswered", doc, |v| {
        print_unanswered(v, profile)
    });
    Ok(())
}

/// The comments on the channel's videos waiting for an answer, as
/// `comment-unanswered/v1`.
pub fn unanswered_doc<T: Transport>(ctx: &Ctx, t: &T) -> Result<Value, CliError> {
    let channel = ctx.channel()?;
    let s = ctx.session(t)?;
    let (raw, truncated) = youtube::threads(&s, ThreadScope::Channel(&channel.id), false, None)?;
    let (threads, failed) = complete(&s, &raw, &channel.id)?;
    // The videos' titles and addresses, 50 to a request.
    let ids: Vec<String> = threads
        .iter()
        .map(|c| c.post_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut posts: BTreeMap<String, Post> = BTreeMap::new();
    for v in youtube::videos(&s, &ids)? {
        let p = youtube::post(&v)?;
        posts.insert(p.id.clone(), p);
    }
    let mut rows: Vec<Waiting> = threads
        .iter()
        .filter_map(|th| {
            let post = posts.get(&th.post_id).cloned().unwrap_or_else(|| {
                // A video the list did not return: its address alone.
                let mut p = Post::new(PLATFORM, th.post_id.clone());
                p.url = Some(google::watch_url(&th.post_id, false));
                p
            });
            comments::pending(th, &post)
        })
        .collect();
    rows.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let cut_posts: Vec<String> = threads
        .iter()
        .filter(|c| c.replies_cut)
        .map(|c| c.post_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let failed: Vec<FailedPost> = failed
        .iter()
        .map(|(post, e)| FailedPost {
            post_id: post.clone(),
            error: e.message().to_string(),
        })
        .collect();
    // Held comments are not shown to the public and cannot be answered
    // until approved; count them so they are not missed.
    let held = match youtube::threads(&s, ThreadScope::Channel(&channel.id), true, None) {
        Ok((h, _)) => h.len(),
        Err(e) if e.is_auth() || e.key_not_given() => return Err(e),
        Err(e) => {
            eprintln!("warning: counting held comments failed: {}", e.message());
            0
        }
    };
    Ok(comments::report(
        ids.len(),
        rows,
        truncated,
        cut_posts,
        failed,
        held,
    ))
}

fn print_unanswered(v: &Value, profile: &ProfileUse) {
    {
        let rows = v["unanswered"].as_array().cloned().unwrap_or_default();
        if rows.is_empty() {
            println!(
                "Nothing waits for an answer ({} video(s) with comments checked).",
                v["posts_checked"]
            );
        }
        for r in &rows {
            println!(
                "{} on \"{}\" by {}{}",
                r["created_at"]
                    .as_str()
                    .map(|t| t.get(..16).unwrap_or(t))
                    .unwrap_or("-"),
                one_line(r["post"].as_str().unwrap_or("-"), 48),
                one_line(r["author"].as_str().unwrap_or("-"), 40),
                if r["replies_cut"] == true {
                    " (some replies did not read; one may be ours)"
                } else {
                    ""
                }
            );
            println!(
                "  {}",
                one_line(r["text"].as_str().unwrap_or_default(), 300)
            );
            println!(
                "  {}",
                profile.command(&format!(
                    "comments reply {} {} \"…\"",
                    r["post_id"].as_str().unwrap_or("-"),
                    r["comment_id"].as_str().unwrap_or("-")
                ))
            );
        }
        if v["held_for_review"].as_u64().unwrap_or(0) > 0 {
            println!(
                "{} comment(s) are held for review: approve or remove them in YouTube Studio.",
                v["held_for_review"]
            );
        }
    }
}

pub fn reply<T: Transport>(ctx: &Ctx, a: &ReplyArgs, t: &T) -> Result<(), CliError> {
    let doc = reply_doc(ctx, a, t)?;
    output::emit(ctx.json(), "comment-reply", doc, |v| {
        if v["dry_run"] == true {
            println!(
                "Dry run: would reply to {} ({}): \"{}\". Nothing was sent.",
                one_line(v["in_reply_to"].as_str().unwrap_or("-"), 40),
                v["comment_id"].as_str().unwrap_or("-"),
                one_line(v["text"].as_str().unwrap_or_default(), 200)
            );
        } else {
            println!(
                "Replied to {}: {}",
                one_line(v["in_reply_to"].as_str().unwrap_or("-"), 40),
                v["url"].as_str().unwrap_or("-")
            );
        }
    });
    Ok(())
}

/// The reply, checked, sent and read back, as `comment-reply/v1`.
pub fn reply_doc<T: Transport>(ctx: &Ctx, a: &ReplyArgs, t: &T) -> Result<Value, CliError> {
    let (post_id, comment_id, text) = a.parts()?;
    check_id("video", post_id)?;
    check_id("comment", comment_id)?;
    let text = comments::check_reply(text)?;
    let channel = ctx.channel()?;
    if !a.dry_run {
        confirm::gate(
            &ctx.common,
            a.force,
            &format!(
                "Reply as {} to comment {comment_id} on video {post_id}: \"{}\"?",
                channel.title,
                one_line(text, 120)
            ),
        )?;
    }
    let s = if a.dry_run {
        ctx.session(t)?
    } else {
        ctx.session_as(t, &channel)?
    };
    let target = youtube::comment_by_id(&s, comment_id)?;
    let parent =
        youtube::text(&target["snippet"]["parentId"]).unwrap_or_else(|| comment_id.to_string());
    let thread_raw = youtube::thread_by_id(&s, &parent)?;
    let (mut thread, _) = youtube::thread(&thread_raw, &channel.id)?;
    if thread.post_id != post_id {
        return Err(CliError::Usage(format!(
            "comment {comment_id} is on video {}, not {post_id}",
            thread.post_id
        )));
    }
    // Every reply, read for itself: a thread's count and its included
    // replies can lag a reply just sent, and the duplicate check must see it.
    thread.replies = youtube::all_replies(&s, &parent, post_id, &channel.id)?;
    if let Some(dup) = comments::same_reply(&thread, comment_id, text) {
        return Err(CliError::Other(format!(
            "this channel already replied with that text after comment {comment_id} ({})",
            dup.comment_id
        ))
        .because(DUPLICATE_REPLY)
        .with_remedy("nothing was sent; reply with other words if a second answer is meant"));
    }
    let author = youtube::text(&target["snippet"]["authorDisplayName"]).unwrap_or_default();
    let mut doc = CommentReply::new(PLATFORM, post_id, comment_id, text, a.dry_run);
    doc.extra.insert("parent_id".into(), json!(parent));
    doc.extra.insert("in_reply_to".into(), json!(author));
    if a.dry_run {
        return to_json(&doc);
    }
    let made = youtube::insert_reply(&s, &parent, text)?;
    let reply_id = youtube::text(&made["id"])
        .ok_or_else(|| CliError::Upstream("YouTube took the reply but gave no id".into()))?;
    // The read-back: the reply is there, as this channel, under the thread.
    let back = youtube::comment_by_id(&s, &reply_id).map_err(|e| {
        CliError::Upstream(format!(
            "YouTube answered with reply {reply_id}, but reading it back failed: {}",
            e.message()
        ))
        .with_remedy(format!(
            "check `{}` before replying again",
            s.profile.command(&format!("comments list {post_id}"))
        ))
    })?;
    let readback = youtube::comment(&back, post_id, &channel.id)?;
    if !readback.yours
        || youtube::text(&back["snippet"]["parentId"]).as_deref() != Some(parent.as_str())
    {
        return Err(CliError::Upstream(format!(
            "reply {reply_id} reads back, but not as this channel's reply under {parent}"
        )));
    }
    doc.url = Some(google::comment_url(post_id, &reply_id));
    doc.reply_id = Some(reply_id);
    if let Some(at) = readback.created_at {
        doc.extra.insert("created_at".into(), json!(at));
    }
    if readback.held_for_review == Some(true) {
        doc.extra.insert("held_for_review".into(), json!(true));
    }
    to_json(&doc)
}
