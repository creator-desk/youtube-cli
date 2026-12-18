//! The commands end to end against a stand-in for Google (tests/support):
//! sign-in, an upload that loses its connection and resumes, a rerun that
//! finishes an interrupted upload, the ledger that stops a second post,
//! lists in the social/v1 shapes, and replies checked before and after.

mod support;

use std::io::{Read, Write};
use std::net::TcpStream;

use pk_cli_config::profile::ProfileName;
use pk_cli_core::transport::{HttpRequest, HttpResponse, Transport};
use pk_cli_core::CliError;
use pk_cli_secrets::Secret;
use support::*;

use pk_cli_core::output::tagged;
use pk_cli_social::{read, Account, Comment, CommentReply, Post, PostCreate, Unanswered, PROFILE};
use serde::de::DeserializeOwned;
use serde_json::Value;
use youtube::cli::{
    ChannelSetArgs, CommentsListArgs, CreateArgs, ListArgs, LoginArgs, LogoutArgs, ReplyArgs,
    StatusArgs,
};
use youtube::commands::{auth, channel, comments, posts, Ctx, Opener, ProfileUse};
use youtube::ledger;
use youtube::vault::{self as yvault, Vault};

fn create_args(video: &std::path::Path) -> CreateArgs {
    CreateArgs {
        video: video.to_path_buf(),
        caption: Some("Test upload\nA test caption.".into()),
        caption_file: None,
        title: None,
        privacy: Some("public".into()),
        publish_at: None,
        tags: vec!["pixoo".into()],
        category: None,
        language: None,
        made_for_kids: false,
        not_made_for_kids: false,
        synthetic_media: false,
        paid_promotion: false,
        no_notify: false,
        again: false,
        dry_run: false,
        force: true,
    }
}

fn reply_args(args: &[&str]) -> ReplyArgs {
    ReplyArgs {
        args: args.iter().map(|s| s.to_string()).collect(),
        post: None,
        dry_run: false,
        force: true,
        like: false,
    }
}

fn set_args() -> ChannelSetArgs {
    ChannelSetArgs {
        description: None,
        description_file: None,
        keywords: vec![],
        no_keywords: false,
        language: None,
        dry_run: false,
        force: true,
    }
}

/// No `null` anywhere in `v`: the output contract leaves an absent value
/// out.
fn no_null(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Array(a) => a.iter().all(no_null),
        Value::Object(o) => o.values().all(no_null),
        _ => true,
    }
}

fn uploaded(g: &FakeGoogle) -> Vec<Vec<u8>> {
    g.state
        .borrow()
        .sessions
        .values()
        .filter(|u| u.video_id.is_some())
        .map(|u| u.bytes.clone())
        .collect()
}

/// The browser: follows the sign-in address back to the loopback listener
/// with a code and the state it was given.
fn answering_browser() -> Opener {
    Box::new(|url: &str| {
        let q: std::collections::BTreeMap<String, String> = url
            .split_once('?')
            .unwrap()
            .1
            .split('&')
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap();
                (k.to_string(), v.to_string())
            })
            .collect();
        let redirect = q["redirect_uri"].replace("%3A", ":").replace("%2F", "/");
        let state = q["state"].clone();
        assert_eq!(q["access_type"], "offline");
        assert!(q["scope"].contains("youtube.upload") && q["scope"].contains("youtube.force-ssl"));
        std::thread::spawn(move || {
            let rest = redirect.strip_prefix("http://").unwrap();
            let (host, path) = rest.split_once('/').unwrap();
            let mut s = TcpStream::connect(host).unwrap();
            write!(
                s,
                "GET /{path}?code=test-code&state={state} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
        });
        true
    })
}

#[test]
fn sign_in_stores_the_grant_and_the_channel() {
    let dir = temp_dir();
    let (mut ctx, vault) = ctx(&dir);
    ctx.open = answering_browser();
    let g = FakeGoogle::new();
    let args = LoginArgs {
        login_hint: None,
        no_browser: false,
        timeout: 1,
    };
    auth::login_with(&ctx, &args, &g).unwrap();
    assert_eq!(g.state.borrow().token_grants, ["authorization_code"]);
    let tokens = yvault::load_tokens(vault.as_ref(), SIGNIN)
        .unwrap()
        .unwrap();
    assert!(tokens.refresh_token.is_some());
    let ch = ctx.channel().unwrap();
    assert_eq!((ch.id.as_str(), ch.uploads.as_str()), (CHANNEL, UPLOADS));
    // Kept for the profile, not where the CLI kept it before profiles.
    assert!(ctx.config().unwrap().channel.is_none());
    assert!(vault.read(yvault::SIGNIN).unwrap().is_none());
    assert_eq!(ch.scopes.len(), 2);

    // Status reads the config only, unless asked to check.
    auth::status_with(&ctx, &StatusArgs { check: false }, &g).unwrap();
    let before = g.calls();
    auth::status_with(&ctx, &StatusArgs { check: true }, &g).unwrap();
    assert_eq!(g.calls(), before + 1);

    // Logout revokes the refresh token and removes the sign-in.
    auth::logout_with(
        &ctx,
        &LogoutArgs {
            keep_grant: false,
            forget: false,
        },
        &g,
    )
    .unwrap();
    assert_eq!(g.state.borrow().revoked, ["1//test-refresh-token"]);
    assert!(yvault::load_tokens(vault.as_ref(), SIGNIN)
        .unwrap()
        .is_none());
    assert!(ctx.channel().is_err());
    assert!(vault.read(yvault::CLIENT_SECRET).unwrap().is_some());
}

#[test]
fn an_upload_that_loses_its_connection_resumes_and_posts_once() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let g = FakeGoogle::new();
    // Three pieces of 256 KiB and a short fourth; the second drops halfway.
    let file = video_file(&dir, "clip.mp4", 3 * 256 * 1024 + 1000);
    g.state.borrow_mut().drop_piece_at = Some(256 * 1024);
    let doc = posts::create_doc(&ctx, &create_args(&file), &g).unwrap();
    assert_eq!(doc["status"], "processing");
    assert_eq!(doc["platform"], "youtube");
    assert_eq!(doc["title"], "Test upload");
    assert_eq!(doc["dry_run"], false);
    assert_eq!(doc["verified"], true);
    let id = doc["id"].as_str().unwrap().to_string();
    assert!(doc["url"].as_str().unwrap().ends_with(&id));
    assert_eq!(g.state.borrow().opened, 1);
    assert_eq!(uploaded(&g), [std::fs::read(&file).unwrap()]);
    // The dropped piece went again from where the session stood, half in.
    let half = 256 * 1024 + 128 * 1024;
    assert_eq!(
        g.state.borrow().pieces,
        [0, 256 * 1024, half, half + 256 * 1024]
    );
    // The session was asked where it stood after the drop.
    let status_queries = g
        .state
        .borrow()
        .requests
        .iter()
        .filter(|(m, p, _, _)| m == "PUT" && p.ends_with("/videos"))
        .count();
    assert!(status_queries >= 6, "{status_queries}");
    // The metadata sent every declaration.
    let meta = g
        .state
        .borrow()
        .sessions
        .values()
        .next()
        .unwrap()
        .metadata
        .clone();
    assert_eq!(meta["status"]["selfDeclaredMadeForKids"], false);
    assert_eq!(meta["status"]["containsSyntheticMedia"], false);
    assert_eq!(
        meta["paidProductPlacementDetails"]["hasPaidProductPlacement"],
        false
    );

    // The ledger knows it was posted, and a rerun refuses.
    let sha = ledger::sha256_file(&file).unwrap();
    let entry = ledger::load(vault.as_ref(), UPLOADS_PREFIX, &sha)
        .unwrap()
        .unwrap();
    assert_eq!(entry.video_id.as_deref(), Some(id.as_str()));
    assert!(entry.session.is_none());
    let again = posts::create_doc(&ctx, &create_args(&file), &g).unwrap_err();
    assert_eq!(again.exit_code(), 2);
    assert!(again.message().contains("already posted"), "{again}");
    assert_eq!(again.to_json()["error"]["reason"], "already_posted");
    assert_eq!(g.state.borrow().opened, 1);

    // --again posts it a second time.
    let mut twice = create_args(&file);
    twice.again = true;
    posts::create_doc(&ctx, &twice, &g).unwrap();
    assert_eq!(g.state.borrow().opened, 2);
}

#[test]
fn a_rerun_finishes_an_upload_a_dead_network_stopped() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let g = FakeGoogle::new();
    let file = video_file(&dir, "clip.mp4", 2 * 256 * 1024 + 7);
    // The first piece lands, then the network goes.
    let args = create_args(&file);
    let d = posts::draft(&args, &ctx.config().unwrap(), jiff::Timestamp::now()).unwrap();
    let s = ctx.session(&g).unwrap();
    let session = youtube::upload::open_session(&s, &s.upload_base, &d).unwrap();
    let piece = std::fs::read(&file).unwrap()[..256 * 1024].to_vec();
    youtube::upload::send_piece(&s, &session, &piece, 0, d.size, d.content_type);
    // What `posts create` would have saved before the network died.
    let sha = ledger::sha256_file(&file).unwrap();
    ledger::save(
        vault.as_ref(),
        UPLOADS_PREFIX,
        &ledger::Entry {
            sha256: sha.clone(),
            size: d.size,
            title: d.title.clone(),
            channel: None,
            details: Some(ledger::sha256_text(&d.resource().to_string())),
            session: Some(session.clone()),
            video_id: None,
            started_at: "2026-12-09T20:00:00Z".into(),
            finished_at: None,
        },
    )
    .unwrap();
    g.state.borrow_mut().unreachable = true;
    let e = posts::create_doc(&ctx, &args, &g).unwrap_err();
    assert_eq!(e.exit_code(), 5);
    assert!(e.remedy().unwrap_or_default().contains("again"), "{e}");
    assert!(ledger::load(vault.as_ref(), UPLOADS_PREFIX, &sha)
        .unwrap()
        .unwrap()
        .session
        .is_some());

    let mut category = create_args(&file);
    category.category = Some("music".into());
    let e = posts::create_doc(&ctx, &category, &g).unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert_eq!(e.to_json()["error"]["reason"], "category_invalid");

    // Other details cannot resume it.
    g.state.borrow_mut().unreachable = false;
    let mut other = create_args(&file);
    other.caption = Some("A different title".into());
    let e = posts::create_doc(&ctx, &other, &g).unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert!(e.message().contains("other details"), "{e}");
    assert_eq!(e.to_json()["error"]["reason"], "upload_unfinished");

    // The same command resumes from the first piece, in the same session.
    let doc = posts::create_doc(&ctx, &args, &g).unwrap();
    assert_eq!(doc["resumed"], true);
    assert_eq!(g.state.borrow().opened, 1);
    assert_eq!(uploaded(&g), [std::fs::read(&file).unwrap()]);
    // Resumed: the first piece went once, before the network went.
    assert_eq!(g.state.borrow().pieces, [0, 256 * 1024, 2 * 256 * 1024]);
}

#[test]
fn an_expired_session_starts_the_upload_over_once() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let g = FakeGoogle::new();
    let file = video_file(&dir, "clip.mp4", 300 * 1024);
    let args = create_args(&file);
    let d = posts::draft(&args, &ctx.config().unwrap(), jiff::Timestamp::now()).unwrap();
    let stale = format!("{BASE}/upload/youtube/v3/videos?uploadType=resumable&upload_id=teststale");
    g.state.borrow_mut().expired.push(stale.clone());
    let sha = ledger::sha256_file(&file).unwrap();
    ledger::save(
        vault.as_ref(),
        UPLOADS_PREFIX,
        &ledger::Entry {
            sha256: sha,
            size: d.size,
            title: d.title.clone(),
            channel: None,
            details: Some(ledger::sha256_text(&d.resource().to_string())),
            session: Some(stale),
            video_id: None,
            started_at: "2026-12-01T00:00:00Z".into(),
            finished_at: None,
        },
    )
    .unwrap();
    let doc = posts::create_doc(&ctx, &args, &g).unwrap();
    assert_eq!(g.state.borrow().opened, 1);
    assert!(doc["id"].is_string());
}

#[test]
fn a_dry_run_reads_no_keychain_and_sends_nothing() {
    let dir = temp_dir();
    let (ctx, vault) = ctx(&dir);
    vault.delete(yvault::CLIENT_SECRET).unwrap();
    let g = FakeGoogle::new();
    let file = video_file(&dir, "clip.mp4", 1000);
    let mut args = create_args(&file);
    args.dry_run = true;
    args.force = false;
    args.privacy = None;
    args.publish_at = Some("2099-12-20T18:00".into());
    let doc = posts::create_doc(&ctx, &args, &g).unwrap();
    assert_eq!(g.calls(), 0);
    assert_eq!(doc["status"], "dry_run");
    assert_eq!(doc["dry_run"], true);
    // A local time in the configured zone (New York, -05:00 in December).
    assert_eq!(doc["scheduled_at"], "2099-12-20T09:00:00Z");
    assert_eq!(doc["request"]["status"]["privacyStatus"], "private");
    assert_eq!(
        doc["request"]["status"]["publishAt"],
        "2099-12-20T09:00:00Z"
    );
}

#[test]
fn a_write_without_force_asks_and_a_script_cannot_answer() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    let file = video_file(&dir, "clip.mp4", 1000);
    let mut args = create_args(&file);
    args.force = false;
    let e = posts::create_doc(&ctx, &args, &g).unwrap_err();
    assert_eq!(e.exit_code(), 6);
    assert_eq!(g.calls(), 0);
    let mut r = reply_args(&["vid00000002", "Ugtestthread0003", "Thank you!"]);
    r.force = false;
    assert_eq!(
        comments::reply_doc(&ctx, &r, &g).unwrap_err().exit_code(),
        6
    );
    assert_eq!(g.calls(), 0);
}

#[test]
fn posts_list_in_the_social_shape_with_every_count() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    let doc = posts::list_doc(
        &ctx,
        &ListArgs {
            limit: 50,
            since: None,
            until: None,
        },
        &g,
    )
    .unwrap();
    assert_eq!(doc["schema"], "post-list/v1");
    let items = doc["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let short = &items[0];
    assert_eq!(short["id"], "vid00000002");
    assert_eq!(short["kind"], "short");
    assert_eq!(short["url"], "https://www.youtube.com/shorts/vid00000002");
    assert_eq!(short["published_at"], "2026-12-05T18:00:00Z");
    assert_eq!(
        (short["views"].as_u64(), short["likes"].as_u64()),
        (Some(120), Some(9))
    );
    // Counts YouTube does not have are null, never left out.
    assert!(short["shares"].is_null() && short.get("shares").is_some());
    assert!(short["saves"].is_null() && short.get("saves").is_some());
    assert_eq!(short["labels"], serde_json::json!(["pixoo", "test"]));
    assert_eq!(short["visibility"], "public");
    let scheduled = &items[1];
    assert_eq!(scheduled["scheduled_at"], "2026-12-20T23:00:00Z");
    assert!(scheduled.get("published_at").is_none());

    let one = posts::list_doc(
        &ctx,
        &ListArgs {
            limit: 1,
            since: None,
            until: None,
        },
        &g,
    )
    .unwrap();
    assert_eq!(one["items"].as_array().unwrap().len(), 1);
    assert_eq!(one["warnings"][0]["code"], "truncated");

    let since = posts::list_doc(
        &ctx,
        &ListArgs {
            limit: 50,
            since: Some("2026-12-03".into()),
            until: None,
        },
        &g,
    )
    .unwrap();
    assert_eq!(since["items"].as_array().unwrap().len(), 1);

    let got = posts::get_doc(&ctx, "vid00000002", &g).unwrap();
    assert_eq!(got["comments"], 4);
}

#[test]
fn an_ended_access_token_is_renewed_once_and_stored() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let g = FakeGoogle::new();
    g.state.borrow_mut().refuse_next = true;
    posts::get_doc(&ctx, "vid00000002", &g).unwrap();
    assert_eq!(g.state.borrow().token_grants, ["refresh_token"]);
    let stored = yvault::load_tokens(vault.as_ref(), SIGNIN)
        .unwrap()
        .unwrap();
    assert_eq!(stored.access_token, "ya29.test-access-token-2");
    // The refresh token is kept when the answer carries none.
    assert!(stored.refresh_token.is_some());

    // A grant Google ended is exit 3 with the sign-in as the remedy.
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    {
        let mut st = g.state.borrow_mut();
        st.refuse_next = true;
        st.refresh_revoked = true;
    }
    let e = posts::get_doc(&ctx, "vid00000002", &g).unwrap_err();
    assert_eq!(e.exit_code(), 3);
}

#[test]
fn a_spent_quota_is_exit_5_with_the_reset_time() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    g.state.borrow_mut().quota_spent = true;
    let e: CliError = posts::get_doc(&ctx, "vid00000002", &g).unwrap_err();
    assert_eq!(e.exit_code(), 5);
    assert_eq!(e.reason(), Some(youtube::session::QUOTA_EXCEEDED));
    // Not retried: one request.
    assert_eq!(g.count("GET", "/videos"), 1);
}

#[test]
fn comments_list_every_reply_oldest_first_with_answered_marks() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    let doc = comments::list_doc(
        &ctx,
        &CommentsListArgs {
            post_id: "vid00000002".into(),
            held: false,
            limit: None,
        },
        &g,
    )
    .unwrap();
    assert_eq!(doc["schema"], "comment-list/v1");
    let items = doc["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    let t2 = items
        .iter()
        .find(|c| c["comment_id"] == "Ugtestthread0002")
        .unwrap();
    // YouTube sent 2 of 3 replies; the third was read with comments.list.
    let replies: Vec<&str> = t2["replies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["comment_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        replies,
        [
            "Ugtestthread0002.testreply0001",
            "Ugtestthread0002.testreply0002",
            "Ugtestthread0002.testreply0003"
        ]
    );
    assert_eq!(g.count("GET", "/comments"), 1);
    assert_eq!(t2["answered"], true);
    assert_eq!(
        t2["our_reply"]["comment_id"],
        "Ugtestthread0002.testreply0001"
    );
    assert_eq!(t2["replies"][2]["answered"], false);
    assert_eq!(t2["replies"][0]["yours"], true);
    assert!(t2["replies"][0].get("answered").is_none());
    assert_eq!(t2["post_id"], "vid00000002");
    assert_eq!(t2["author_id"], "UCtestviewer000000000002");
    let t3 = items
        .iter()
        .find(|c| c["comment_id"] == "Ugtestthread0003")
        .unwrap();
    assert_eq!(t3["answered"], false);
    assert!(t3.get("our_reply").is_none());
}

#[test]
fn unanswered_names_what_waits_and_counts_held_comments() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    let doc = comments::unanswered_doc(&ctx, &g).unwrap();
    let rows = doc["unanswered"].as_array().unwrap();
    let ids: Vec<&str> = rows
        .iter()
        .map(|r| r["comment_id"].as_str().unwrap())
        .collect();
    // Newest first: a new top-level comment, and the viewer who spoke after
    // our reply. The thread we answered last waits for nothing.
    assert_eq!(ids, ["Ugtestthread0003", "Ugtestthread0002.testreply0003"]);
    assert_eq!(rows[0]["post"], "Test short two");
    assert_eq!(
        rows[0]["post_url"],
        "https://www.youtube.com/shorts/vid00000002"
    );
    assert_eq!(rows[1]["post_id"], "vid00000002");
    assert_eq!(doc["posts_checked"], 1);
    assert_eq!(doc["held_for_review"], 1);
    assert_eq!(doc["truncated"], false);
}

#[test]
fn a_reply_is_checked_sent_once_and_read_back() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();

    // A dry run reads the thread and sends nothing.
    let mut dry = reply_args(&["vid00000002", "Ugtestthread0003", "Thank you!"]);
    dry.dry_run = true;
    let doc = comments::reply_doc(&ctx, &dry, &g).unwrap();
    assert_eq!(doc["dry_run"], true);
    assert!(g.state.borrow().inserted.is_empty());

    // The two-argument form with --post.
    let mut two = reply_args(&["Ugtestthread0003", "Thank you!"]);
    two.post = Some("vid00000002".into());
    let doc = comments::reply_doc(&ctx, &two, &g).unwrap();
    assert_eq!(doc["dry_run"], false);
    assert_eq!(doc["post_id"], "vid00000002");
    assert_eq!(doc["comment_id"], "Ugtestthread0003");
    let reply_id = doc["reply_id"].as_str().unwrap();
    assert!(reply_id.starts_with("Ugtestthread0003."));
    assert!(doc["url"].as_str().unwrap().contains("&lc="));
    assert_eq!(g.state.borrow().inserted.len(), 1);

    // The same words again would be a second, identical reply.
    let e = comments::reply_doc(
        &ctx,
        &reply_args(&["vid00000002", "Ugtestthread0003", "Thank you!"]),
        &g,
    )
    .unwrap_err();
    assert_eq!(e.reason(), Some(comments::DUPLICATE_REPLY));
    assert_eq!(g.state.borrow().inserted.len(), 1);

    // A reply to a reply goes under the thread's top-level comment.
    let doc = comments::reply_doc(
        &ctx,
        &reply_args(&[
            "vid00000002",
            "Ugtestthread0002.testreply0003",
            "At the shop.",
        ]),
        &g,
    )
    .unwrap();
    assert_eq!(doc["parent_id"], "Ugtestthread0002");

    // The wrong video is refused before anything is sent.
    let e = comments::reply_doc(
        &ctx,
        &reply_args(&["vid00000001", "Ugtestthread0001", "Hello"]),
        &g,
    )
    .unwrap_err();
    assert_eq!(e.exit_code(), 2);
    let mut both = reply_args(&["vid00000002", "Ugtestthread0001", "Hello"]);
    both.post = Some("vid00000001".into());
    assert_eq!(
        comments::reply_doc(&ctx, &both, &g)
            .unwrap_err()
            .exit_code(),
        2
    );
    assert_eq!(g.state.borrow().inserted.len(), 2);
}

#[test]
fn channel_set_shows_the_change_sends_it_once_and_reads_it_back() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    let bio = dir.join("bio.txt");
    std::fs::write(
        &bio,
        "Pixel art for a 64 by 64 panel.\r\nNew scenes every week.\n",
    )
    .unwrap();
    let mut a = set_args();
    a.description_file = Some(bio);
    a.keywords = vec!["pixel art, pixoo".into(), "led".into()];
    a.dry_run = true;
    a.force = false;

    // The dry run reads the channel and sends nothing.
    let (doc, failure) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert!(failure.is_none());
    assert_eq!(doc["status"], "dry_run");
    assert_eq!(
        doc["changed"],
        serde_json::json!(["description", "keywords", "default_language"])
    );
    assert_eq!(
        doc["before"]["keywords"],
        serde_json::json!(["pixel", "test channel"])
    );
    assert_eq!(
        doc["after"]["description"],
        "Pixel art for a 64 by 64 panel.\nNew scenes every week."
    );
    assert_eq!(
        doc["after"]["keywords"],
        serde_json::json!(["pixel art", "pixoo", "led"])
    );
    assert_eq!(doc["after"]["default_language"], "en");
    assert_eq!(
        doc["kept"],
        serde_json::json!(["country", "unsubscribedTrailer"])
    );
    assert_eq!(doc["units"], 1);
    assert_eq!(
        (g.count("GET", "/channels"), g.count("PUT", "/channels")),
        (1, 0)
    );
    let text = channel::set_text(&doc);
    assert!(
        text.starts_with(
            "Dry run: would change the description, keywords, default language of Test Channel."
        ),
        "{text}"
    );
    assert!(text.contains("\n  New scenes every week.\n"), "{text}");
    assert!(
        text.contains("Keywords: pixel art, pixoo, led (was pixel, test channel)"),
        "{text}"
    );
    assert!(text.contains("Default language: en (was none)"), "{text}");

    // Sent once, with the settings it does not change, then read back.
    a.dry_run = false;
    a.force = true;
    let (doc, failure) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert!(failure.is_none());
    assert_eq!(doc["status"], "updated");
    assert_eq!(doc["verified"], true);
    assert_eq!(doc["units"], 52);
    {
        let st = g.state.borrow();
        assert_eq!(st.channel_updates.len(), 1);
        let sent = &st.channel_updates[0]["brandingSettings"]["channel"];
        assert_eq!(sent["keywords"], "\"pixel art\" pixoo led");
        assert_eq!(sent["country"], "US");
        assert_eq!(sent["unsubscribedTrailer"], "vid00000001");
        assert_eq!(sent["defaultLanguage"], "en");
        assert!(sent.get("title").is_none());
    }
    assert!(channel::set_text(&doc).starts_with("Changed the description"));

    // The same again changes nothing and sends nothing.
    let (doc, _) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert_eq!(doc["status"], "unchanged");
    assert_eq!(doc["units"], 1);
    assert_eq!(g.state.borrow().channel_updates.len(), 1);

    // Only the keywords: the new description stays.
    let mut k = set_args();
    k.no_keywords = true;
    let (doc, _) = channel::set_doc(&ctx, &k, &g).unwrap();
    assert_eq!(doc["changed"], serde_json::json!(["keywords"]));
    let st = g.state.borrow();
    let sent = &st.channel_updates[1]["brandingSettings"]["channel"];
    assert!(sent.get("keywords").is_none());
    assert_eq!(
        sent["description"],
        "Pixel art for a 64 by 64 panel.\nNew scenes every week."
    );
}

#[test]
fn a_description_already_set_in_studio_is_not_sent_again() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    // Pasted in Studio: a trailing line end, and no default language.
    g.state.borrow_mut().channel["brandingSettings"]["channel"]["description"] =
        serde_json::json!("Pixel art.\n");
    let mut a = set_args();
    a.description = Some("Pixel art.".into());
    let (doc, failure) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert!(failure.is_none());
    assert_eq!(doc["status"], "unchanged");
    assert_eq!(doc["changed"], serde_json::json!([]));
    assert_eq!(doc["units"], 1);
    assert_eq!(g.count("PUT", "/channels"), 0);
    assert!(no_null(&doc), "{doc}");
}

#[test]
fn a_channel_change_that_reads_back_late_or_different_says_so() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let mut a = set_args();
    a.description = Some("New words.".into());
    a.language = Some("en".into());

    // YouTube serves the old settings once more: the second read confirms.
    let g = FakeGoogle::new();
    g.state.borrow_mut().stale_channel_reads = 1;
    let (doc, failure) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert!(failure.is_none());
    assert_eq!(doc["verified"], true);
    assert_eq!(doc["units"], 53);
    assert_eq!(g.count("GET", "/channels"), 3);

    // YouTube keeps other keywords than were sent: the document says what
    // it read, and the run ends in exit 5.
    let g = FakeGoogle::new();
    g.state.borrow_mut().drop_keywords = true;
    a.keywords = vec!["pixoo".into()];
    let (doc, failure) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert_eq!(doc["status"], "updated");
    assert_eq!(doc["verified"], false);
    assert_eq!(doc["read_back"]["keywords"], serde_json::json!([]));
    assert_eq!(
        doc["mismatched"],
        serde_json::json!({"keywords": {"sent": "pixoo"}})
    );
    let e = failure.unwrap();
    assert_eq!(e.exit_code(), 5);
    assert!(e.message().contains("keywords"), "{}", e.message());
    assert_eq!(g.state.borrow().channel_updates.len(), 1);
    assert_eq!(g.count("GET", "/channels"), 4);
    assert!(channel::set_text(&doc).contains("did not read back as sent"));
    assert!(no_null(&doc), "{doc}");

    // YouTube adds a setting the request did not carry: only `read`.
    let g = FakeGoogle::new();
    g.state.borrow_mut().add_on_update = Some(("someNewSetting", serde_json::json!("on")));
    a.keywords = vec![];
    let (doc, failure) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert_eq!(doc["verified"], false);
    assert_eq!(
        doc["mismatched"],
        serde_json::json!({"someNewSetting": {"read": "on"}})
    );
    assert_eq!(failure.unwrap().exit_code(), 5);
    assert!(no_null(&doc), "{doc}");
}

#[test]
fn a_channel_change_whose_answer_fails_is_read_back_before_it_is_reported() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let mut a = set_args();
    a.description = Some("New words.".into());

    // A 503 after YouTube applied it: read back, reported as made, exit 0.
    let g = FakeGoogle::new();
    g.state.borrow_mut().update_fails = Some((503, true));
    let (doc, failure) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert!(failure.is_none());
    assert_eq!(doc["status"], "updated");
    assert_eq!(doc["verified"], true);
    assert!(doc["write_error"].as_str().unwrap().contains("503"));
    assert_eq!(g.count("PUT", "/channels"), 1);

    // A 503 that changed nothing: it reads as it was, so exit 5 and no
    // document, with the rerun as the remedy.
    let g = FakeGoogle::new();
    g.state.borrow_mut().update_fails = Some((503, false));
    let e = channel::set_doc(&ctx, &a, &g).unwrap_err();
    assert_eq!(e.exit_code(), 5);
    assert!(e.remedy().unwrap().contains("nothing changed"));
    assert_eq!(g.count("PUT", "/channels"), 1);
    assert_eq!(g.count("GET", "/channels"), 4);

    // A refusal (400) is not read back: YouTube said why.
    let g = FakeGoogle::new();
    g.state.borrow_mut().update_fails = Some((400, false));
    assert_eq!(channel::set_doc(&ctx, &a, &g).unwrap_err().exit_code(), 5);
    assert_eq!(g.count("GET", "/channels"), 1);
}

#[test]
fn a_setting_this_cli_does_not_know_goes_back_as_it_was() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    g.state.borrow_mut().channel["brandingSettings"]["channel"]["someNewSetting"] =
        serde_json::json!("on");
    let mut a = set_args();
    a.description = Some("New words.".into());
    let (doc, failure) = channel::set_doc(&ctx, &a, &g).unwrap();
    assert!(failure.is_none());
    assert_eq!(doc["verified"], true);
    assert_eq!(
        doc["kept"],
        serde_json::json!(["country", "someNewSetting", "unsubscribedTrailer"])
    );
    let st = g.state.borrow();
    assert_eq!(
        st.channel_updates[0]["brandingSettings"]["channel"]["someNewSetting"],
        "on"
    );
    assert_eq!(
        st.channel["brandingSettings"]["channel"]["someNewSetting"],
        "on"
    );
}

#[test]
fn channel_set_checks_its_arguments_and_asks_before_any_request() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    let nothing = set_args();
    assert_eq!(
        channel::set_doc(&ctx, &nothing, &g)
            .unwrap_err()
            .exit_code(),
        2
    );
    let mut long = set_args();
    long.description = Some("x".repeat(1001));
    assert_eq!(
        channel::set_doc(&ctx, &long, &g).unwrap_err().exit_code(),
        2
    );
    let mut quoted = set_args();
    quoted.keywords = vec!["say \"hi\"".into()];
    assert_eq!(
        channel::set_doc(&ctx, &quoted, &g).unwrap_err().exit_code(),
        2
    );
    // A script that cannot answer the question stops before the Keychain
    // and the network, even for a change that would turn out to be none.
    let mut asks = set_args();
    asks.description = Some("New words.".into());
    asks.force = false;
    assert_eq!(
        channel::set_doc(&ctx, &asks, &g).unwrap_err().exit_code(),
        6
    );
    assert_eq!(g.calls(), 0);

    let out = temp_dir();
    let (signed_out, _) = support::ctx(&out);
    assert_eq!(
        channel::set_doc(&signed_out, &asks, &g)
            .unwrap_err()
            .exit_code(),
        3
    );
    assert_eq!(g.calls(), 0);
}

#[test]
fn every_api_request_carried_the_current_token() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    comments::unanswered_doc(&ctx, &g).unwrap();
    let st = g.state.borrow();
    assert!(st
        .requests
        .iter()
        .filter(|(_, p, _, _)| p.starts_with("/youtube/"))
        .all(|(_, _, _, authed)| *authed));
}

/// A document as creator-portal reads it: with `read` and its own tag.
fn reads_as<T: DeserializeOwned>(doc: &Value, schema: &str) -> T {
    read(doc, schema).unwrap_or_else(|e| panic!("{schema}: {e}\n{doc:#}"))
}

/// A list's items, each read as the profile's record.
fn items_as<T: DeserializeOwned>(doc: &Value, schema: &str) -> Vec<T> {
    assert_eq!(doc["schema"], schema);
    doc["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| serde_json::from_value(i.clone()).unwrap_or_else(|e| panic!("{schema}: {e}")))
        .collect()
}

#[test]
fn every_document_reads_as_social_v1() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();

    let accounts: Vec<Account> =
        items_as(&channel::accounts_doc(&ctx, &g).unwrap(), "account-list/v1");
    assert_eq!(
        (
            accounts[0].followers,
            accounts[0].following,
            accounts[0].posts
        ),
        (Some(56), None, Some(2))
    );

    let list = posts::list_doc(
        &ctx,
        &ListArgs {
            limit: 50,
            since: None,
            until: None,
        },
        &g,
    )
    .unwrap();
    let all: Vec<Post> = items_as(&list, "post-list/v1");
    assert_eq!(all[0].counts.views, Some(120));
    assert_eq!((all[0].counts.shares, all[0].counts.saves), (None, None));
    let one: Post = reads_as(
        &tagged("post", posts::get_doc(&ctx, "vid00000002", &g).unwrap()),
        "post/v1",
    );
    assert_eq!(one.labels, ["pixoo", "test"]);

    let threads: Vec<Comment> = items_as(
        &comments::list_doc(
            &ctx,
            &CommentsListArgs {
                post_id: "vid00000002".into(),
                held: false,
                limit: None,
            },
            &g,
        )
        .unwrap(),
        "comment-list/v1",
    );
    assert!(threads.iter().all(|t| t.platform == "youtube"));

    let waiting: Unanswered = reads_as(
        &comments::unanswered_doc(&ctx, &g).unwrap(),
        "comment-unanswered/v1",
    );
    assert_eq!(waiting.unanswered.len(), 2);

    let mut dry = reply_args(&["vid00000002", "Ugtestthread0003", "Thank you!"]);
    dry.dry_run = true;
    let r: CommentReply = reads_as(
        &comments::reply_doc(&ctx, &dry, &g).unwrap(),
        "comment-reply/v1",
    );
    assert!(r.dry_run && r.reply_id.is_none());
    let sent: CommentReply = reads_as(
        &comments::reply_doc(
            &ctx,
            &reply_args(&["vid00000002", "Ugtestthread0003", "Thank you!"]),
            &g,
        )
        .unwrap(),
        "comment-reply/v1",
    );
    assert!(!sent.dry_run && sent.reply_id.is_some());

    let file = video_file(&dir, "clip.mp4", 1000);
    let mut a = create_args(&file);
    a.dry_run = true;
    let pc: PostCreate = reads_as(&posts::create_doc(&ctx, &a, &g).unwrap(), "post-create/v1");
    assert_eq!((pc.status.as_str(), pc.dry_run), ("dry_run", true));
    a.dry_run = false;
    let pc: PostCreate = reads_as(&posts::create_doc(&ctx, &a, &g).unwrap(), "post-create/v1");
    assert_eq!((pc.status.as_str(), pc.dry_run), ("processing", false));
    assert!(pc.id.is_some() && pc.url.is_some());

    // `--like` is the profile's; YouTube cannot like a comment.
    let mut like = reply_args(&["vid00000002", "Ugtestthread0003", "Hi"]);
    like.like = true;
    assert_eq!(
        comments::reply_doc(&ctx, &like, &g)
            .unwrap_err()
            .exit_code(),
        2
    );
    assert_eq!(PROFILE, "social/v1");
}

#[test]
fn the_adopted_profile_uses_the_earlier_sign_in_where_it_is() {
    let dir = temp_dir();
    // What the CLI kept before profiles: the sign-in at `signin`, the
    // channel at the config's top level, a ledger under `upload/`.
    let (mut ctx, vault) = signed_in(&dir);
    let tokens = yvault::load_tokens(vault.as_ref(), SIGNIN)
        .unwrap()
        .unwrap();
    vault.delete(SIGNIN).unwrap();
    yvault::save_tokens(vault.as_ref(), yvault::SIGNIN, &tokens).unwrap();
    let channel = ctx.channel().unwrap();
    let home = ProfileName::parse("home").unwrap();
    let mut cfg = ctx.config().unwrap();
    cfg.set_channel_of(&ProfileName::parse(TEST_PROFILE).unwrap(), None)
        .unwrap();
    cfg.channel = Some(channel.clone());
    cfg.profiles
        .adopt_legacy(home.clone(), yvault::SIGNIN)
        .unwrap();
    ctx.store.save(&cfg).unwrap();
    ctx.profile = Some(ProfileUse::of(&cfg.profiles, home).unwrap());
    let account = ctx.profile().unwrap().clone();
    assert_eq!(account.signin, "signin");
    assert_eq!(account.uploads, "upload/");

    // It reads the earlier channel and acts with the earlier sign-in.
    assert_eq!(ctx.channel().unwrap(), channel);
    let g = FakeGoogle::new();
    auth::status_with(&ctx, &StatusArgs { check: true }, &g).unwrap();
    assert_eq!(g.calls(), 1);
    // Profile `work`, never signed in, is still signed out.
    ctx.profile =
        Some(ProfileUse::of(&cfg.profiles, ProfileName::parse(TEST_PROFILE).unwrap()).unwrap());
    assert_eq!(ctx.channel().unwrap_err().exit_code(), 3);
    assert_eq!(ctx.session(&g).err().unwrap().exit_code(), 3);
}

/// The `sh` blocks under "Rolling back to 0.1.x" in CHANGELOG.md: the way
/// back to 0.1, then the way up again.
#[cfg(unix)]
fn rollback_steps() -> [String; 2] {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/CHANGELOG.md");
    let text = std::fs::read_to_string(path).unwrap();
    let section = text.split_once("### Rolling back to 0.1.x").unwrap().1;
    let section = section.split("\n## ").next().unwrap();
    let blocks: Vec<String> = section
        .split("```sh")
        .skip(1)
        .map(|block| block.split_once("```").unwrap().0.to_string())
        .collect();
    blocks.try_into().unwrap()
}

/// The documented steps as written, each run twice, with what 0.1 writes in
/// between.
#[cfg(unix)]
#[test]
fn the_way_back_to_0_1_and_up_again_gives_back_working_profiles() {
    let dir = temp_dir();
    let (mut ctx, vault) = signed_in(&dir);
    let at = |f: &str| dir.join(f);
    let json =
        |f: &str| -> Value { serde_json::from_slice(&std::fs::read(at(f)).unwrap()).unwrap() };
    let tokens = yvault::load_tokens(vault.as_ref(), SIGNIN)
        .unwrap()
        .unwrap();
    let channel = ctx.channel().unwrap();

    // An install of 0.1: one sign-in, its channel at the top level.
    vault.delete(SIGNIN).unwrap();
    yvault::save_tokens(vault.as_ref(), yvault::SIGNIN, &tokens).unwrap();
    let mut old = json("config.json");
    old.as_object_mut().unwrap().remove("profiles");
    old["channel"] = serde_json::to_value(&channel).unwrap();
    std::fs::write(at("config.json"), old.to_string()).unwrap();

    // Upgraded: `work` adopts it and signs in again, `home` is added.
    let (work, home) = (profile("work"), profile("home"));
    ctx.update_config(|c| c.profiles.adopt_legacy(work.clone(), yvault::SIGNIN))
        .unwrap();
    ctx.update_config(|c| {
        c.profiles.add_keyed_by_name(home.clone());
        c.set_channel_of(&work, Some(channel.clone()))?;
        c.set_channel_of(&home, Some(channel.clone()))
    })
    .unwrap();
    yvault::save_tokens(vault.as_ref(), "home/signin", &tokens).unwrap();
    let upgraded = json("config.json");
    assert!(upgraded.get("channel").is_none());

    // `~/.config/youtube` is the test's directory.
    let shell_home = temp_dir();
    std::fs::create_dir_all(shell_home.join(".config")).unwrap();
    std::os::unix::fs::symlink(&dir, shell_home.join(".config/youtube")).unwrap();
    // Nothing of this machine's environment: a `youtube` line in a block
    // would fail here, not reach an installed one and the real Keychain.
    let run = |script: &str| -> Result<(), String> {
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &shell_home)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        out.status
            .success()
            .then_some(())
            .ok_or_else(|| format!("{}: {said}\n{script}", out.status))
    };
    let files = || {
        ["", ".profiles", ".pre-profiles"]
            .map(|end| std::fs::read(at(&format!("config.json{end}"))).ok())
    };
    let twice = |script: &str| {
        run(script).unwrap_or_else(|e| panic!("{e}"));
        let after = files();
        assert!(run(script).is_err(), "a second run stops: {script}");
        assert_eq!(files(), after, "a second run changes nothing: {script}");
    };
    let [back, up] = rollback_steps();

    // Back to 0.1, which finds its channel, and writes the config.
    twice(&back);
    assert_eq!(json("config.json.profiles"), upgraded);
    let mut old = json("config.json");
    assert_eq!(old["channel"]["id"], CHANNEL);
    assert!(old.get("profiles").is_none());
    old["time_zone"] = "Europe/Paris".into();
    std::fs::write(at("config.json"), old.to_string()).unwrap();

    // Run once more after 0.1 wrote: the saved profiles are still there.
    assert!(run(&back).is_err());
    assert_eq!(json("config.json.profiles"), upgraded);
    assert_eq!(json("config.json"), old);

    twice(&up);
    assert!(!at("config.json.profiles").exists());
    assert_eq!(json("config.json"), upgraded);
    let cfg = ctx.config().unwrap();
    for (name, signin, uploads) in [
        (&work, yvault::SIGNIN, "upload/"),
        (&home, "home/signin", "home/upload/"),
    ] {
        let prof = ProfileUse::of(&cfg.profiles, name.clone()).unwrap();
        assert_eq!(
            (prof.signin.as_str(), prof.uploads.as_str()),
            (signin, uploads)
        );
        ctx.profile = Some(prof);
        assert_eq!(ctx.channel().unwrap(), channel);
        let g = FakeGoogle::new();
        auth::status_with(&ctx, &StatusArgs { check: true }, &g).unwrap();
        assert_eq!(g.calls(), 1, "{name}");
    }
    // A later change leaves the copy: what 0.1 wrote last, for another way
    // back.
    ctx.update_config(|c| c.set("category_id", "22")).unwrap();
    assert_eq!(json("config.json.pre-profiles"), old);

    // With no copy to restore, the profiles are saved and come back too.
    std::fs::remove_file(at("config.json.pre-profiles")).unwrap();
    let now = json("config.json");
    for _ in 0..2 {
        assert!(run(&back).is_err());
        assert_eq!(json("config.json"), now);
        assert_eq!(json("config.json.profiles"), now);
    }
    // 0.1 wrote nothing: this version's file is not kept as 0.1's.
    twice(&up);
    assert_eq!(json("config.json"), now);
    assert!(!at("config.json.pre-profiles").exists());

    // 0.1 wrote its own: that is kept, also when its channel's title looks
    // like the key.
    assert!(run(&back).is_err());
    old["channel"]["title"] = "profiles".into();
    std::fs::write(at("config.json"), old.to_string()).unwrap();
    twice(&up);
    assert_eq!(json("config.json"), now);
    assert_eq!(json("config.json.pre-profiles"), old);
}

#[test]
fn forget_leaves_a_sign_in_no_profile_has_adopted() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    // The sign-in kept before profiles, not adopted yet.
    let tokens = yvault::load_tokens(vault.as_ref(), SIGNIN)
        .unwrap()
        .unwrap();
    yvault::save_tokens(vault.as_ref(), yvault::SIGNIN, &tokens).unwrap();
    // Entries no configured profile points to (`profiles leftovers`).
    for n in ["gone/signin", "gone/upload/aa"] {
        vault.write(n, &Secret::new("kept")).unwrap();
    }
    let g = FakeGoogle::new();
    auth::logout_with(
        &ctx,
        &LogoutArgs {
            keep_grant: true,
            forget: true,
        },
        &g,
    )
    .unwrap();
    // `--forget` took the profile's sign-in and only that: the earlier one is
    // still there to adopt, and the client both others renew with stays.
    assert_eq!(
        vault.names().unwrap(),
        [
            yvault::CLIENT_SECRET,
            "gone/signin",
            "gone/upload/aa",
            yvault::SIGNIN
        ]
    );
    assert!(ctx.config().unwrap().client_id.is_some());
}

/// `--forget` over cli-common's own vault, with its key in memory: whether
/// the shared client and the key are still there afterwards.
fn forget_beside(others: &[&str], damaged: bool) -> (bool, bool, Vec<String>) {
    use pk_cli_auth::vault::{KeyStore, MemoryKeys, Vault as Sealed};
    use std::sync::Arc;

    struct Shared(Arc<MemoryKeys>);
    impl KeyStore for Shared {
        fn get(&self, account: &str) -> Result<Option<Secret>, CliError> {
            self.0.get(account)
        }
        fn set(&self, account: &str, value: &Secret) -> Result<(), CliError> {
            self.0.set(account, value)
        }
        fn delete(&self, account: &str) -> Result<bool, CliError> {
            self.0.delete(account)
        }
    }

    let dir = temp_dir();
    let (mut ctx, memory) = signed_in(&dir);
    let keys = Arc::new(MemoryKeys::new());
    let sealed = Arc::new(Sealed::new(Shared(keys.clone()), dir.join("vault")));
    for n in memory.names().unwrap() {
        let value = memory.read(&n).unwrap().unwrap();
        sealed.put(&n, &value).unwrap();
    }
    for n in others {
        sealed.put(n, &Secret::new("kept")).unwrap();
    }
    if damaged {
        std::fs::write(dir.join("vault/damaged.pkv"), "not an entry").unwrap();
    }
    ctx.vault = sealed.clone();
    let args = LogoutArgs {
        keep_grant: true,
        forget: true,
    };
    auth::logout_with(&ctx, &args, &FakeGoogle::new()).unwrap();
    let client = sealed.contains(yvault::CLIENT_SECRET).unwrap();
    assert_eq!(client, ctx.config().unwrap().client_id.is_some());
    assert!(!sealed.contains(SIGNIN).unwrap());
    let key = keys.get(pk_cli_auth::vault::KEY_ACCOUNT).unwrap().is_some();
    (client, key, sealed.names().unwrap())
}

#[test]
fn forget_takes_the_client_and_the_key_only_when_nothing_needs_them() {
    // Nothing else: the client goes, then the key.
    assert_eq!(forget_beside(&[], false), (false, false, vec![]));
    // The upload ledger stays, so the key does; the client has no use.
    assert_eq!(
        forget_beside(&["work/upload/aa"], false),
        (false, true, vec!["work/upload/aa".to_string()])
    );
    // Another sign-in, named by no configured profile, needs both.
    assert_eq!(
        forget_beside(&["gone/signin"], false),
        (
            true,
            true,
            vec![yvault::CLIENT_SECRET.to_string(), "gone/signin".to_string()]
        )
    );
    // A file that does not decrypt may be a sign-in.
    let (client, key, _) = forget_beside(&[], true);
    assert!(client && key);
}

#[test]
fn forget_takes_the_earlier_configs_copy_only_with_what_it_names() {
    let args = |forget| LogoutArgs {
        keep_grant: true,
        forget,
    };
    let dir = temp_dir();
    let (mut ctx, vault) = signed_in(&dir);
    let tokens = yvault::load_tokens(vault.as_ref(), SIGNIN)
        .unwrap()
        .unwrap();
    yvault::save_tokens(vault.as_ref(), yvault::SIGNIN, &tokens).unwrap();
    ctx.update_config(|c| {
        c.profiles
            .adopt_legacy(ProfileName::parse("old").unwrap(), yvault::SIGNIN)
    })
    .unwrap();
    let copy = dir.join("config.json.pre-profiles");
    std::fs::write(&copy, "{}").unwrap();
    let g = FakeGoogle::new();

    // `work`: the adopted profile stays signed in, and needs the client.
    let doc = auth::logout_doc(&ctx, &args(true), &g).unwrap();
    assert_eq!(doc["removed"], true);
    assert_eq!(doc["client_removed"], false);
    let why = doc["client_kept"].as_str().unwrap();
    assert!(why.contains("other sign-ins need it"), "{why}");
    assert!(copy.exists());

    // The adopted profile itself, with the client still needed by `work`.
    yvault::save_tokens(vault.as_ref(), SIGNIN, &tokens).unwrap();
    let cfg = ctx.config().unwrap();
    let old = ProfileName::parse("old").unwrap();
    ctx.profile = Some(ProfileUse::of(&cfg.profiles, old).unwrap());
    let doc = auth::logout_doc(&ctx, &args(false), &g).unwrap();
    assert!(doc.get("client_kept").is_none(), "not asked to forget");
    assert!(copy.exists());
    let doc = auth::logout_doc(&ctx, &args(true), &g).unwrap();
    assert!(doc["client_kept"].as_str().is_some());
    assert!(!copy.exists());

    // The last sign-in: the client goes, and a copy with it.
    std::fs::write(&copy, "{}").unwrap();
    let cfg = ctx.config().unwrap();
    let work = ProfileName::parse(TEST_PROFILE).unwrap();
    ctx.profile = Some(ProfileUse::of(&cfg.profiles, work).unwrap());
    let doc = auth::logout_doc(&ctx, &args(true), &g).unwrap();
    assert_eq!(doc["client_removed"], true);
    assert_eq!(doc["vault_key_removed"], true);
    assert!(doc.get("client_kept").is_none());
    assert!(!copy.exists());
}

/// A sign-in whose profile another command changes while the browser is
/// open, with the profile and the entries the vault held once it stopped.
fn sign_in_while(change: fn(&mut youtube::config::Config)) -> (CliError, Ctx, Vec<String>) {
    let dir = temp_dir();
    let (mut ctx, vault) = ctx(&dir);
    let store = store(&dir);
    let browser = answering_browser();
    ctx.open = Box::new(move |url| {
        youtube::config::update(&store, |c| {
            change(c);
            Ok(())
        })
        .unwrap();
        browser(url)
    });
    let args = LoginArgs {
        login_hint: None,
        no_browser: false,
        timeout: 1,
    };
    let e = auth::login_with(&ctx, &args, &FakeGoogle::new()).unwrap_err();
    (e, ctx, vault.names().unwrap())
}

#[test]
fn a_sign_in_does_not_undo_what_changed_while_the_browser_was_open() {
    let home = || ProfileName::parse("home").unwrap();
    let work = || ProfileName::parse(TEST_PROFILE).unwrap();

    // Removed meanwhile: not brought back, and no sign-in left behind.
    let (e, ctx, entries) = sign_in_while(|c| {
        c.profiles
            .remove(&ProfileName::parse(TEST_PROFILE).unwrap());
        c.profiles.add(ProfileName::parse("home").unwrap());
    });
    assert_eq!(e.exit_code(), 1);
    let cfg = ctx.config().unwrap();
    assert!(!cfg.profiles.contains(&work()) && cfg.profiles.contains(&home()));
    assert_eq!(entries, [yvault::CLIENT_SECRET]);

    // Removed and added again: another profile, which gets no sign-in.
    let (e, ctx, entries) = sign_in_while(|c| {
        let work = ProfileName::parse(TEST_PROFILE).unwrap();
        c.profiles.remove(&work);
        c.profiles.add(work);
    });
    assert_eq!(e.exit_code(), 1);
    assert_eq!(entries, [yvault::CLIENT_SECRET]);
    let cfg = ctx.config().unwrap();
    assert!(cfg.channel_of(&work()).unwrap().is_none());

    // Another OAuth client meanwhile: it stays, and no channel is recorded
    // for a sign-in it could not renew.
    let (e, ctx, _) =
        sign_in_while(|c| c.client_id = Some("001-test.apps.googleusercontent.com".into()));
    assert!(e.to_string().contains("OAuth client"));
    let cfg = ctx.config().unwrap();
    assert!(cfg.client_id.unwrap().starts_with("001-"));
    assert!(ctx.channel().is_err());
}

/// A rename while the browser is open changes nothing the sign-in stores: it
/// is the renamed profile's, and a new profile of the earlier name has none.
#[test]
fn a_sign_in_whose_profile_is_renamed_meanwhile_is_its_own() {
    let dir = temp_dir();
    let (mut ctx, vault) = ctx(&dir);
    let store = store(&dir);
    let browser = answering_browser();
    ctx.open = Box::new(move |url| {
        youtube::config::update(&store, |c| {
            c.profiles.rename(&profile("work"), &profile("own"))?;
            Ok(c.profiles.add(profile("work")))
        })
        .unwrap();
        browser(url)
    });
    let args = LoginArgs {
        login_hint: None,
        no_browser: false,
        timeout: 1,
    };
    auth::login_with(&ctx, &args, &FakeGoogle::new()).unwrap();
    assert_eq!(vault.names().unwrap(), [yvault::CLIENT_SECRET, SIGNIN]);
    let cfg = ctx.config().unwrap();
    let channel = |n: &str| cfg.channel_of(&profile(n)).unwrap().map(|c| c.id);
    assert_eq!(channel("own").as_deref(), Some(CHANNEL));
    assert_eq!(channel("work"), None);
    // This command goes on as the profile it started as.
    assert_eq!(ctx.channel().unwrap().id, CHANNEL);
}

/// A renewal whose profile is removed while Google answers stores nothing.
#[test]
fn a_renewal_does_not_bring_a_removed_profile_back() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let other = store(&dir);
    let t = Meanwhile {
        google: FakeGoogle::new(),
        during: |r: &pk_cli_core::transport::HttpRequest| {
            if r.url.ends_with("/token") {
                youtube::config::update(&other, |c| {
                    c.profiles.remove(&profile("work"));
                    Ok(c.profiles.add(profile("work")))
                })
                .unwrap();
                vault.delete(SIGNIN).unwrap();
            }
        },
    };
    let s = ctx.session(&t).unwrap();
    let refused = s.tokens().access_token.clone();
    assert_eq!(s.renew(Some(&refused)).unwrap_err().exit_code(), 1);
    assert_eq!(vault.names().unwrap(), [yvault::CLIENT_SECRET]);
}

fn profile(name: &str) -> ProfileName {
    ProfileName::parse(name).unwrap()
}

#[test]
fn a_refused_second_sign_in_puts_the_first_one_back() {
    let dir = temp_dir();
    let (mut ctx, vault) = signed_in(&dir);
    let first = vault.read(SIGNIN).unwrap().unwrap().expose().to_string();
    let first = first.replace("test-access", "first-access");
    vault.write(SIGNIN, &Secret::new(first.clone())).unwrap();
    let args = || LoginArgs {
        login_hint: None,
        no_browser: false,
        timeout: 1,
    };
    let recorded = ctx.channel().unwrap();
    let (other, browser) = (store(&dir), answering_browser());
    ctx.open = Box::new(move |url| {
        youtube::config::update(&other, |c| {
            c.client_id = Some("001-test.apps.googleusercontent.com".into());
            Ok(())
        })
        .unwrap();
        browser(url)
    });
    auth::login_with(&ctx, &args(), &FakeGoogle::new()).unwrap_err();
    assert_eq!(vault.read(SIGNIN).unwrap().unwrap().expose(), first);
    assert_eq!(ctx.channel().unwrap(), recorded);

    // With none before it, the refused one is removed.
    vault.delete(SIGNIN).unwrap();
    ctx.update_config(|c| {
        c.client_id = Some(CLIENT_ID.into());
        Ok(())
    })
    .unwrap();
    auth::login_with(&ctx, &args(), &FakeGoogle::new()).unwrap_err();
    assert!(!vault.contains(SIGNIN).unwrap());
}

#[test]
fn a_logout_keeps_what_another_command_stored_meanwhile() {
    let forget = || LogoutArgs {
        keep_grant: false,
        forget: true,
    };
    // Another OAuth client, stored during the revocation: its id and its
    // secret stay.
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let other = store(&dir);
    let t = Meanwhile {
        google: FakeGoogle::new(),
        during: |_: &_| {
            vault
                .write(yvault::CLIENT_SECRET, &Secret::new("new-secret"))
                .unwrap();
            youtube::config::update(&other, |c| {
                c.client_id = Some("001-test.apps.googleusercontent.com".into());
                Ok(())
            })
            .unwrap();
        },
    };
    let copy = dir.join("config.json.pre-profiles");
    std::fs::write(&copy, "{}").unwrap();
    let doc = auth::logout_doc(&ctx, &forget(), &t).unwrap();
    assert_eq!(doc["client_removed"], false);
    assert!(doc["client_kept"]
        .as_str()
        .unwrap()
        .contains("different client"));
    assert!(copy.exists(), "neither the client nor its profile went");
    let cfg = ctx.config().unwrap();
    assert!(cfg.client_id.unwrap().starts_with("001-"));
    assert!(vault.contains(yvault::CLIENT_SECRET).unwrap());
    assert!(!vault.contains(SIGNIN).unwrap() && ctx.channel().is_err());

    // A sign-in stored right after the delete: its channel stays.
    let dir = temp_dir();
    let (mut ctx, vault) = signed_in(&dir);
    ctx.vault = std::sync::Arc::new(SignedInAgain {
        inner: vault.clone(),
        entry: SIGNIN,
    });
    auth::logout_with(&ctx, &forget(), &FakeGoogle::new()).unwrap();
    assert!(vault.contains(SIGNIN).unwrap());
    assert_eq!(ctx.channel().unwrap().id, CHANNEL);
    // That sign-in renews through the client, so `--forget` left it.
    assert!(ctx.config().unwrap().client_id.is_some());
    assert!(vault.contains(yvault::CLIENT_SECRET).unwrap());

    // The profile removed meanwhile: refused, and not brought back.
    let dir = temp_dir();
    let (ctx, _vault) = signed_in(&dir);
    let other = store(&dir);
    let t = Meanwhile {
        google: FakeGoogle::new(),
        during: |_: &_| {
            youtube::config::update(&other, |c| Ok(c.profiles.remove(&profile("work")))).unwrap();
        },
    };
    let e = auth::logout_with(&ctx, &forget(), &t).unwrap_err();
    assert_eq!(e.exit_code(), 1);
    assert!(ctx.config().unwrap().profiles.is_empty());
}

/// `profiles remove work`, as another command does it while this one runs.
fn remove_work(dir: &std::path::Path, vault: &yvault::MemoryVault) {
    let store = store(dir);
    let host = youtube::commands::profiles::Host {
        store: &store,
        vault,
        lock: &pk_cli_auth::refresh_lock::RefreshLock::at(dir.join("refresh.lock")),
        note: &|_| {},
    };
    let cmd = pk_cli_config::profile::command::ProfilesCommand::Remove {
        name: "work".into(),
        force: true,
    };
    let quiet = pk_cli_core::CommonArgs {
        quiet: true,
        ..Default::default()
    };
    youtube::commands::profiles::run(&cmd, &host, &quiet).unwrap();
}

#[test]
fn an_upload_does_not_recreate_a_removed_profiles_ledger() {
    // Removed as the upload session opens, and then added again or not.
    for added in [false, true] {
        let dir = temp_dir();
        let (ctx, vault) = signed_in(&dir);
        let file = video_file(&dir, "clip.mp4", 600_000);
        let t = Meanwhile {
            google: FakeGoogle::new(),
            during: |r: &pk_cli_core::transport::HttpRequest| {
                if r.method == "POST" {
                    remove_work(&dir, &vault);
                    if added {
                        youtube::config::update(&store(&dir), |c| {
                            Ok(c.profiles.add(profile("work")))
                        })
                        .unwrap();
                    }
                }
            },
        };
        let e = posts::create_doc(&ctx, &create_args(&file), &t).unwrap_err();
        assert_eq!(e.exit_code(), 1, "{e}");
        assert_eq!(t.google.count("PUT", "/upload/youtube/v3/videos"), 0);
        assert!(uploaded(&t.google).is_empty());
        assert_eq!(vault.names().unwrap(), [yvault::CLIENT_SECRET]);
    }

    // Removed once bytes are going: the post lands, and no record is left.
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let file = video_file(&dir, "clip.mp4", 600_000);
    let done = std::cell::Cell::new(false);
    let t = Meanwhile {
        google: FakeGoogle::new(),
        during: |r: &pk_cli_core::transport::HttpRequest| {
            if r.method == "PUT" && !done.replace(true) {
                remove_work(&dir, &vault);
            }
        },
    };
    posts::create_doc(&ctx, &create_args(&file), &t).unwrap();
    assert_eq!(uploaded(&t.google).len(), 1);
    assert_eq!(vault.names().unwrap(), [yvault::CLIENT_SECRET]);
}

/// A rename at any point of an upload leaves its record in place, and a rerun
/// under the new name refuses the file.
#[test]
fn an_upload_keeps_its_ledger_through_a_rename() {
    for at in ["POST", "PUT"] {
        let dir = temp_dir();
        let (mut ctx, vault) = signed_in(&dir);
        let file = video_file(&dir, "clip.mp4", 600_000);
        let renamed = std::cell::Cell::new(false);
        let t = Meanwhile {
            google: FakeGoogle::new(),
            during: |r: &pk_cli_core::transport::HttpRequest| {
                if r.method == at && !renamed.replace(true) {
                    youtube::config::update(&store(&dir), |c| {
                        c.profiles.rename(&profile("work"), &profile("own"))?;
                        Ok(c.profiles.add(profile("work")))
                    })
                    .unwrap();
                }
            },
        };
        posts::create_doc(&ctx, &create_args(&file), &t).unwrap();
        assert_eq!(uploaded(&t.google).len(), 1);
        let sha = ledger::sha256_file(&file).unwrap();
        let entry = ledger::load(vault.as_ref(), UPLOADS_PREFIX, &sha)
            .unwrap()
            .unwrap();
        assert!(entry.video_id.is_some() && entry.session.is_none());

        let cfg = ctx.config().unwrap();
        ctx.profile = Some(ProfileUse::of(&cfg.profiles, profile("own")).unwrap());
        let e = posts::create_doc(&ctx, &create_args(&file), &FakeGoogle::new()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("already posted"), "{e}");
    }
}

/// `work` renamed to `own`, and another profile added under its earlier name.
fn give_away_the_name(dir: &std::path::Path) {
    youtube::config::update(&store(dir), |c| {
        c.profiles.rename(&profile("work"), &profile("own"))?;
        Ok(c.profiles.add(profile("work")))
    })
    .unwrap();
}

/// The profile as the binary looks it up, so it is followed through a rename.
fn require_work(ctx: &mut Ctx) {
    let mut arg = pk_cli_config::profile::ProfileArg::default();
    arg.profile = Some("work".into());
    ctx.require(&arg).unwrap();
}

/// A network that goes down with the first piece, while the profile is
/// renamed: the remedy is for the profile that was uploading.
#[test]
fn a_failed_uploads_remedy_names_the_profile_as_it_is_called_now() {
    use pk_cli_core::transport::{HttpRequest, HttpResponse, Transport};
    struct Down<'a> {
        google: FakeGoogle,
        dir: &'a std::path::Path,
        change: fn(&std::path::Path),
        done: std::cell::Cell<bool>,
    }
    impl Transport for Down<'_> {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, CliError> {
            if request.method != "PUT" {
                return self.google.send(request).await;
            }
            if !self.done.replace(true) {
                (self.change)(self.dir);
            }
            Err(CliError::Upstream("no route".into()))
        }
    }
    let removed: fn(&std::path::Path) = |dir| {
        youtube::config::update(&store(dir), |c| Ok(c.profiles.remove(&profile("work")))).unwrap();
    };
    for (change, want) in [
        (
            give_away_the_name as fn(&std::path::Path),
            "youtube --profile own posts create",
        ),
        (removed, "youtube --profile <NAME> posts create"),
    ] {
        let dir = temp_dir();
        let (mut ctx, _vault) = signed_in(&dir);
        require_work(&mut ctx);
        let file = video_file(&dir, "clip.mp4", 600_000);
        let t = Down {
            google: FakeGoogle::new(),
            dir: &dir,
            change,
            done: false.into(),
        };
        let e = posts::create_doc(&ctx, &create_args(&file), &t).unwrap_err();
        assert!(e.remedy().unwrap().contains(want), "{e}");
    }
}

/// A rename while Google revokes the grant: the document names the profile
/// that was signed out, and the other one keeps its sign-in.
#[test]
fn a_logout_names_the_profile_as_it_is_called_now() {
    for forget in [false, true] {
        let dir = temp_dir();
        let (mut ctx, vault) = signed_in(&dir);
        require_work(&mut ctx);
        let t = Meanwhile {
            google: FakeGoogle::new(),
            during: |_: &_| give_away_the_name(&dir),
        };
        let args = LogoutArgs {
            keep_grant: false,
            forget,
        };
        let doc = auth::logout_doc(&ctx, &args, &t).unwrap();
        assert_eq!(doc["profile"], "own");
        assert_eq!(doc["removed"], true);
        assert!(!vault.contains(SIGNIN).unwrap());
    }
}

/// With the vault's key lost a sign-in can still be removed here; that its
/// grant stays at Google is said.
#[test]
fn a_logout_needs_no_vault_key() {
    use pk_cli_auth::vault::{MemoryKeys, Vault as Sealed};
    let dir = temp_dir();
    let (mut ctx, _) = signed_in(&dir);
    let sealed = |keys| Sealed::new(keys, dir.join("vault"));
    sealed(MemoryKeys::new())
        .put(SIGNIN, &Secret::new("{}"))
        .unwrap();
    ctx.vault = std::sync::Arc::new(sealed(MemoryKeys::new()));
    let args = LogoutArgs {
        keep_grant: false,
        forget: false,
    };
    let g = FakeGoogle::new();
    let doc = auth::logout_doc(&ctx, &args, &g).unwrap();
    assert_eq!(
        (&doc["removed"], &doc["revoked"]),
        (&true.into(), &false.into())
    );
    assert!(doc["revoke_error"].is_string());
    assert!(!ctx.vault.contains(SIGNIN).unwrap() && ctx.channel().is_err());
}

/// A key that was not given is not lost. A logout stops with nothing deleted
/// and nothing sent to Google, and so does a new sign-in, before the browser.
#[test]
fn a_logout_and_a_sign_in_stop_when_the_key_is_not_given() {
    for refused in refusals() {
        let dir = temp_dir();
        let (mut ctx, memory) = signed_in(&dir);
        let code = refused.exit_code();
        let (given, asked) = sealed(&dir, &memory, Refusing(refused));
        ctx.vault = asked;
        let g = FakeGoogle::new();
        for (keep_grant, forget) in [(false, false), (false, true), (true, true)] {
            let args = LogoutArgs { keep_grant, forget };
            let e = auth::logout_doc(&ctx, &args, &g).unwrap_err();
            assert_eq!(e.exit_code(), code, "{e}");
        }
        ctx.open = Box::new(|_: &str| panic!("the browser was opened"));
        let args = LoginArgs {
            login_hint: None,
            no_browser: false,
            timeout: 1,
        };
        let e = auth::login_with(&ctx, &args, &g).unwrap_err();
        assert_eq!(e.exit_code(), code, "{e}");
        // Nor does a check call the sign-in lapsed.
        let e = auth::status_with(&ctx, &StatusArgs { check: true }, &g).unwrap_err();
        assert!(e.key_not_given() && e.exit_code() == code, "{e}");
        assert!(!e.to_string().contains("auth login"), "{e}");
        assert!(ctx.vault.before_signin().unwrap_err().key_not_given());
        assert_eq!(g.calls(), 0);
        assert!(yvault::load_tokens(&given, SIGNIN).unwrap().is_some());
        assert!(given.contains(yvault::CLIENT_SECRET).unwrap());
        assert_eq!(ctx.channel().unwrap().id, CHANNEL);

        // Nothing to revoke, nothing to read: the sign-in goes.
        let args = LogoutArgs {
            keep_grant: true,
            forget: false,
        };
        let doc = auth::logout_doc(&ctx, &args, &g).unwrap();
        assert_eq!(doc["removed"], true);
    }
}

/// YouTube not reached says nothing of the sign-in.
#[test]
fn a_check_that_reaches_no_one_calls_no_sign_in_lapsed() {
    struct Offline;
    impl Transport for Offline {
        async fn send(&self, _: HttpRequest) -> Result<HttpResponse, CliError> {
            Err(CliError::Upstream("offline".into()))
        }
    }
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let e = auth::status_with(&ctx, &StatusArgs { check: true }, &Offline).unwrap_err();
    assert_eq!((e.exit_code(), e.message()), (5, "offline"));
}

/// One sign-in that does not read, in a vault whose key does, is removed.
#[test]
fn a_logout_removes_a_damaged_sign_in() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    vault.write(SIGNIN, &Secret::new("{nope")).unwrap();
    let args = LogoutArgs {
        keep_grant: false,
        forget: false,
    };
    let doc = auth::logout_doc(&ctx, &args, &FakeGoogle::new()).unwrap();
    assert_eq!(
        (&doc["removed"], &doc["revoked"]),
        (&true.into(), &false.into())
    );
    assert!(doc["revoke_error"].is_string());
    assert!(!vault.contains(SIGNIN).unwrap());
}

/// The tokens of another sign-in, which the stand-in takes as they are.
fn other_signin() -> Secret {
    Secret::new(
        serde_json::json!({
            "access_token": "ya29.test-access-token",
            "token_type": "Bearer",
            "refresh_token": "1//test-refresh-token-other",
            "expires_in": 3600,
            "obtained_at": youtube::session::now(),
        })
        .to_string(),
    )
}

/// Another command holds the lock and stores a sign-in after this one deleted
/// the first. Both were deleted here, so both grants are revoked.
#[test]
fn a_logout_revokes_every_sign_in_it_deletes() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let lock = pk_cli_auth::refresh_lock::RefreshLock::at(dir.join("refresh.lock"));
    let (held, holding) = std::sync::mpsc::channel();
    let v = vault.clone();
    let other = std::thread::spawn(move || {
        lock.hold(|| {
            held.send(()).unwrap();
            while v.contains(SIGNIN)? {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            v.write(SIGNIN, &other_signin())
        })
        .unwrap();
    });
    holding.recv().unwrap();
    let args = LogoutArgs {
        keep_grant: false,
        forget: false,
    };
    let g = FakeGoogle::new();
    let doc = auth::logout_doc(&ctx, &args, &g).unwrap();
    other.join().unwrap();
    assert_eq!(doc["revoked"], true);
    assert!(!vault.contains(SIGNIN).unwrap());
    assert_eq!(
        g.state.borrow().revoked,
        ["1//test-refresh-token", "1//test-refresh-token-other"]
    );
}

/// Google hears of it while the sign-in is still stored, so a logout that is cut
/// off there can be run again.
#[test]
fn a_logout_revokes_before_it_deletes() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let stored = std::cell::Cell::new(false);
    let t = Meanwhile {
        google: FakeGoogle::new(),
        during: |_: &_| stored.set(vault.contains(SIGNIN).unwrap()),
    };
    let args = LogoutArgs {
        keep_grant: false,
        forget: false,
    };
    auth::logout_doc(&ctx, &args, &t).unwrap();
    assert!(stored.get() && !vault.contains(SIGNIN).unwrap());
    assert_eq!(t.google.state.borrow().revoked.len(), 1);
}

/// The lock stays another command's past the wait: the sign-in is deleted all
/// the same, so its grant is revoked, and only then is the lock the error.
#[test]
fn a_logout_without_the_lock_still_revokes() {
    for google_fails in [false, true] {
        let dir = temp_dir();
        let (mut ctx, vault) = signed_in(&dir);
        let path = dir.join("refresh.lock");
        let at = || pk_cli_auth::refresh_lock::RefreshLock::at(&path);
        ctx.lock = at().wait_at_most(std::time::Duration::from_millis(50));
        let g = FakeGoogle::new();
        let args = LogoutArgs {
            keep_grant: false,
            forget: false,
        };
        let held = at();
        let e = held
            .hold(|| {
                Ok(if google_fails {
                    auth::logout_doc(&ctx, &args, &RevokeFails(&g))
                } else {
                    auth::logout_doc(&ctx, &args, &g)
                })
            })
            .unwrap()
            .unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(!vault.contains(SIGNIN).unwrap());
        assert_eq!(
            e.message().contains("revoking at Google failed"),
            google_fails
        );
        let want: &[&str] = if google_fails {
            &[]
        } else {
            &["1//test-refresh-token"]
        };
        assert_eq!(g.state.borrow().revoked, want);
    }
}

/// As above, with another sign-in stored while Google is told of the first: the
/// delete finds that one, and it is revoked too before the lock is the error.
#[test]
fn a_logout_without_the_lock_revokes_what_was_stored_meanwhile() {
    let dir = temp_dir();
    let (mut ctx, vault) = signed_in(&dir);
    let path = dir.join("refresh.lock");
    let at = || pk_cli_auth::refresh_lock::RefreshLock::at(&path);
    ctx.lock = at().wait_at_most(std::time::Duration::from_millis(50));
    let first = std::cell::Cell::new(true);
    let t = Meanwhile {
        google: FakeGoogle::new(),
        during: |_: &_| {
            if first.replace(false) {
                vault.write(SIGNIN, &other_signin()).unwrap();
            }
        },
    };
    let args = LogoutArgs {
        keep_grant: false,
        forget: false,
    };
    let e = at()
        .hold(|| Ok(auth::logout_doc(&ctx, &args, &t)))
        .unwrap()
        .unwrap_err();
    assert_eq!(e.exit_code(), 5, "{e}");
    assert!(!vault.contains(SIGNIN).unwrap());
    assert_eq!(
        t.google.state.borrow().revoked,
        ["1//test-refresh-token", "1//test-refresh-token-other"]
    );
}

/// Google, with the address that revokes out of reach.
struct RevokeFails<'a>(&'a FakeGoogle);

impl pk_cli_core::transport::Transport for RevokeFails<'_> {
    async fn send(
        &self,
        request: pk_cli_core::transport::HttpRequest,
    ) -> Result<pk_cli_core::transport::HttpResponse, CliError> {
        if request.url.ends_with("/revoke") {
            return Err(CliError::Upstream("could not reach Google".into()));
        }
        self.0.send(request).await
    }
}

fn other_channel(g: &FakeGoogle) {
    g.state.borrow_mut().channel["id"] = "UCtestchannel00000000002".into();
}

/// A sign-in stored while a command runs is used only when it is for the
/// channel the command started for.
#[test]
fn a_renewal_takes_no_other_channels_sign_in() {
    for same in [true, false] {
        let dir = temp_dir();
        let (ctx, vault) = signed_in(&dir);
        let g = FakeGoogle::new();
        let s = ctx.session(&g).unwrap();
        vault.write(SIGNIN, &other_signin()).unwrap();
        if !same {
            other_channel(&g);
        }
        // Google refuses the first token, so the stored one is read again.
        let renewed = s.renew(Some("another token"));
        if same {
            renewed.unwrap();
            assert_eq!(
                s.tokens().refresh_token.as_deref(),
                Some("1//test-refresh-token-other")
            );
        } else {
            let e = renewed.unwrap_err();
            assert_eq!(e.exit_code(), 3);
            assert_eq!(e.to_json()["error"]["reason"], "account_mismatch");
            assert_eq!(
                s.tokens().refresh_token.as_deref(),
                Some("1//test-refresh-token")
            );
        }
    }
}

/// The sign-in acts as another channel than the config says and the person
/// was shown: nothing public is sent.
#[test]
fn a_post_and_a_reply_are_not_sent_as_another_channel() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let file = video_file(&dir, "clip.mp4", 1000);
    let g = FakeGoogle::new();
    other_channel(&g);
    let reply = reply_args(&["vid00000001", "comment1", "Thanks"]);
    for e in [
        posts::create_doc(&ctx, &create_args(&file), &g).unwrap_err(),
        comments::reply_doc(&ctx, &reply, &g).unwrap_err(),
    ] {
        assert_eq!(e.exit_code(), 3, "{e}");
        assert_eq!(e.to_json()["error"]["reason"], "account_mismatch");
    }
    assert_eq!(g.state.borrow().opened, 0);
    assert_eq!(g.count("GET", "/channels"), 2);
    assert_eq!(g.calls(), 2);
}

/// `--forget` says whose sign-in keeps the client: a renamed profile's by the
/// name it has now, and one no profile has by its storage name.
#[test]
fn the_kept_client_is_explained_by_the_names_of_now() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let stored = ctx
        .update_config(|c| {
            c.profiles.add(profile("home"));
            c.profiles.stored(&profile("home"))
        })
        .unwrap();
    let home = stored.storage().to_string();
    for n in [&format!("{home}/signin"), "gone/signin"] {
        vault.write(n, &Secret::new("kept")).unwrap();
    }
    ctx.update_config(|c| c.profiles.rename(&profile("home"), &profile("brand")))
        .unwrap();
    let args = LogoutArgs {
        keep_grant: true,
        forget: true,
    };
    let doc = auth::logout_doc(&ctx, &args, &FakeGoogle::new()).unwrap();
    let why = doc["client_kept"].as_str().unwrap();
    assert!(why.contains("brand") && why.contains("gone"), "{why}");
    assert!(!why.contains(&home), "{why}");
    assert_eq!(doc["client_removed"], false);
}

/// A context whose config was lost and made anew after `file` was posted: the
/// same channel signed in again, under a storage name of its own. Returns
/// where the upload ledger is kept.
fn lost_config(dir: &std::path::Path, file: &std::path::Path) -> (Ctx, String) {
    let (mut ctx, vault) = signed_in(dir);
    posts::create_doc(&ctx, &create_args(file), &FakeGoogle::new()).unwrap();
    let channel = ctx.channel().unwrap();
    let signin = vault.read(SIGNIN).unwrap().unwrap();
    ctx.update_config(|c| {
        c.profiles.remove(&profile("work"));
        Ok(c.profiles.add(profile("work")))
    })
    .unwrap();
    require_work(&mut ctx);
    vault
        .write(&ctx.profile().unwrap().signin, &signin)
        .unwrap();
    ctx.set_channel(Some(channel)).unwrap();
    (ctx, "work".into())
}

/// The README's "A lost config": a video posted before is refused, `posts
/// uploads` still lists it, and `posts recover` takes the ledger over beside
/// what was posted since.
#[test]
fn a_lost_configs_ledger_refuses_a_repeat_and_is_recovered() {
    let dir = temp_dir();
    let file = video_file(&dir, "clip.mp4", 1000);
    let (ctx, earlier) = lost_config(&dir, &file);
    let sha = ledger::sha256_file(&file).unwrap();
    let g = FakeGoogle::new();
    let e = posts::create_doc(&ctx, &create_args(&file), &g).unwrap_err();
    assert_eq!(e.exit_code(), 2);
    assert_eq!(e.to_json()["error"]["reason"], "already_posted");
    assert!(
        e.message().contains("already posted as https://") && e.message().contains("`work`"),
        "{e}"
    );
    let remedy = e.remedy().unwrap();
    assert!(
        remedy.contains(&format!("posts recover {earlier}")) && remedy.contains("--again"),
        "{remedy}"
    );
    assert_eq!(g.state.borrow().opened, 0);

    // What a scheduler reads after a refusal.
    let doc = posts::uploads_doc(&ctx).unwrap();
    let listed = &doc["items"][0];
    assert_eq!(listed["sha256"], sha.as_str());
    assert_eq!(listed["storage_name"], earlier.as_str());
    assert_eq!(listed["ownerless"], true);
    assert_eq!(listed["channel_id"], CHANNEL);
    let id = listed["video_id"].as_str().unwrap().to_string();

    // Posted since the loss.
    let since = video_file(&dir, "since.mp4", 2000);
    posts::create_doc(&ctx, &create_args(&since), &g).unwrap();
    let doc = posts::recover_doc(&ctx, &earlier, false).unwrap();
    assert_eq!(
        (&doc["profile"], &doc["added"]),
        (&"work".into(), &1.into())
    );
    assert_eq!(
        posts::recover_doc(&ctx, &earlier, false).unwrap()["added"],
        0
    );
    let doc = posts::uploads_doc(&ctx).unwrap();
    let items = doc["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.get("storage_name").is_none()));
    assert!(items.iter().any(|i| i["video_id"] == id.as_str()));

    // Without the earlier ledger, the profile's own refuses both.
    ctx.vault
        .delete(&format!("{earlier}/upload/{sha}"))
        .unwrap();
    for f in [&file, &since] {
        let e = posts::create_doc(&ctx, &create_args(f), &g).unwrap_err();
        assert_eq!(e.to_json()["error"]["reason"], "already_posted");
        assert!(!e.to_string().contains("recover"), "{e}");
    }
    assert_eq!(g.state.borrow().opened, 1);
    assert_eq!(
        posts::recover_doc(&ctx, &earlier, false)
            .unwrap_err()
            .exit_code(),
        4
    );
    // A ledger another profile has is not taken.
    let own = ctx.profile().unwrap().stored.storage().to_string();
    assert_eq!(
        posts::recover_doc(&ctx, &own, false)
            .unwrap_err()
            .exit_code(),
        2
    );
}

/// The README's "A lost config" for the profile that had adopted the sign-in
/// from before profiles: `adopt` gives it its ledger back. With `work` added
/// instead, `posts recover upload` does.
#[test]
fn a_lost_config_gives_the_adopted_ledger_back() {
    for adopt in [true, false] {
        let dir = temp_dir();
        let file = video_file(&dir, "clip.mp4", 1000);
        let (mut ctx, vault) = signed_in(&dir);
        let channel = ctx.channel().unwrap();
        let signin = vault.read(SIGNIN).unwrap().unwrap();
        let make = |ctx: &mut Ctx, adopt: bool| {
            ctx.update_config(|c| {
                c.profiles.remove(&profile("work"));
                if adopt {
                    c.profiles.adopt_legacy(profile("work"), yvault::SIGNIN)?;
                } else {
                    c.profiles.add(profile("work"));
                }
                Ok(())
            })
            .unwrap();
            require_work(ctx);
            let entry = &ctx.profile().unwrap().signin;
            vault.write(entry, &signin).unwrap();
            ctx.set_channel(Some(channel.clone())).unwrap();
        };
        let g = FakeGoogle::new();
        make(&mut ctx, true);
        posts::create_doc(&ctx, &create_args(&file), &g).unwrap();
        make(&mut ctx, adopt);
        let e = posts::create_doc(&ctx, &create_args(&file), &g).unwrap_err();
        assert_eq!(e.to_json()["error"]["reason"], "already_posted");
        assert_eq!(
            e.to_string().contains("posts recover upload"),
            !adopt,
            "{e}"
        );
        if !adopt {
            assert_eq!(
                posts::recover_doc(&ctx, "upload", false).unwrap()["added"],
                1
            );
        }
    }
}

/// With nobody to ask, `posts create` reads no key on its way to exit 6.
#[test]
fn a_post_that_cannot_be_confirmed_reads_no_key() {
    for refused in refusals() {
        let dir = temp_dir();
        let (mut ctx, memory) = signed_in(&dir);
        let file = video_file(&dir, "clip.mp4", 1000);
        let sha = ledger::sha256_file(&file).unwrap();
        memory
            .write(&format!("{UPLOADS_PREFIX}{sha}"), &Secret::new("{}"))
            .unwrap();
        let code = refused.exit_code();
        ctx.vault = sealed(&dir, &memory, Refusing(refused)).1;
        let mut args = create_args(&file);
        let g = FakeGoogle::new();
        let e = posts::create_doc(&ctx, &args, &g).unwrap_err();
        assert_eq!(e.exit_code(), code, "{e}");
        args.force = false;
        let e = posts::create_doc(&ctx, &args, &g).unwrap_err();
        assert_eq!(e.exit_code(), 6, "{e}");
        assert_eq!(g.calls(), 0);
    }
}

/// An entry of `file`, as a ledger keeps it.
fn entry(file: &std::path::Path, channel: Option<&str>, video: Option<&str>) -> ledger::Entry {
    ledger::Entry {
        sha256: ledger::sha256_file(file).unwrap(),
        size: 1000,
        title: "Test upload".into(),
        channel: channel.map(str::to_string),
        details: None,
        session: (video.is_none()).then(|| "https://example.com/session".into()),
        video_id: video.map(str::to_string),
        started_at: "2026-12-09T20:00:00Z".into(),
        finished_at: video.map(|_| "2026-12-09T20:01:00Z".into()),
    }
}

/// `posts recover` takes only what is this channel's: never another's, nor,
/// without the flag, what names none, and with it no open upload of those.
#[test]
fn recovering_a_ledger_takes_only_this_channels_entries() {
    const OTHER: &str = "UCtestchannel00000000002";
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let v = vault.as_ref();
    let file = |n: usize| video_file(&dir, &format!("clip{n}.mp4"), 1000 + n);
    let files: Vec<_> = (0..7).map(file).collect();
    let load = |n: usize| {
        let sha = ledger::sha256_file(&files[n]).unwrap();
        ledger::load(v, UPLOADS_PREFIX, &sha)
    };
    let lost = "lost/upload/";
    for (n, channel, video) in [
        (0, Some(CHANNEL), Some("vid00000010")),
        (1, Some(CHANNEL), None),
        (2, Some(OTHER), Some("vid00000012")),
        (3, Some(OTHER), None),
        (4, None, Some("vid00000014")),
        (5, None, None),
        (6, Some(CHANNEL), Some("vid00000016")),
    ] {
        ledger::save(v, lost, &entry(&files[n], channel, video)).unwrap();
    }
    // The profile's own: one begun that the other says was posted, and one
    // that does not read.
    ledger::save(v, UPLOADS_PREFIX, &entry(&files[0], Some(CHANNEL), None)).unwrap();
    let damaged = ledger::sha256_file(&files[6]).unwrap();
    let damaged = format!("{UPLOADS_PREFIX}{damaged}");
    vault.write(&damaged, &Secret::new("{nope")).unwrap();

    let doc = posts::recover_doc(&ctx, "lost", false).unwrap();
    let counts = |doc: &Value| {
        ["added", "other_channel", "no_channel", "own_unreadable"].map(|k| doc[k].as_u64().unwrap())
    };
    assert_eq!(counts(&doc), [2, 2, 2, 1]);
    assert_eq!(
        load(0).unwrap().unwrap().video_id.as_deref(),
        Some("vid00000010")
    );
    assert!(load(1).unwrap().unwrap().session.is_some());
    for n in 2..6 {
        assert!(load(n).unwrap().is_none(), "{n}");
    }
    assert!(load(6).is_err());
    let e = posts::create_doc(&ctx, &create_args(&files[0]), &FakeGoogle::new()).unwrap_err();
    assert_eq!(e.to_json()["error"]["reason"], "already_posted");

    let doc = posts::recover_doc(&ctx, "lost", true).unwrap();
    assert_eq!(counts(&doc), [2, 2, 0, 1]);
    assert!(load(4).unwrap().unwrap().video_id.is_some());
    assert!(load(5).unwrap().unwrap().session.is_none());

    // As the warning says: the damaged one forgotten, the other is taken.
    vault.delete(&damaged).unwrap();
    assert_eq!(
        counts(&posts::recover_doc(&ctx, "lost", true).unwrap())[0],
        1
    );
    assert!(load(6).unwrap().unwrap().video_id.is_some());

    // A channel there is none of: nothing says whose the entries are.
    ctx.set_channel(None).unwrap();
    let e = posts::recover_doc(&ctx, "lost", true).unwrap_err();
    assert_eq!(e.exit_code(), 3);
}

/// An upload left open on one channel is not finished as another, after the
/// profile was signed in again as that one.
#[test]
fn an_open_upload_of_another_channel_is_not_resumed() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let file = video_file(&dir, "clip.mp4", 1000);
    let open = entry(&file, Some("UCtestchannel00000000002"), None);
    ledger::save(vault.as_ref(), UPLOADS_PREFIX, &open).unwrap();
    let g = FakeGoogle::new();
    for again in [false, true] {
        let mut args = create_args(&file);
        args.again = again;
        let e = posts::create_doc(&ctx, &args, &g).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(e.to_json()["error"]["reason"], "upload_unfinished");
        assert!(e.remedy().unwrap().contains("posts forget"), "{e}");
    }
    assert_eq!(g.calls(), 0);
}

/// Another command changes the file's record while this one asks.
#[test]
fn a_record_changed_while_the_question_stands_stops_the_upload() {
    let posted = |file: &std::path::Path| entry(file, Some(CHANNEL), Some("vid00000010"));
    for (before, after, reason) in [
        (false, true, Some("already_posted")),
        (true, false, None),
        (true, true, Some("already_posted")),
    ] {
        let dir = temp_dir();
        let (mut ctx, vault) = signed_in(&dir);
        let file = video_file(&dir, "clip.mp4", 1000);
        let mut args = create_args(&file);
        let g = FakeGoogle::new();
        if before {
            // This profile's own try, stopped by the network.
            g.state.borrow_mut().unreachable = true;
            posts::create_doc(&ctx, &args, &g).unwrap_err();
            g.state.borrow_mut().unreachable = false;
        }
        let opened = g.state.borrow().opened;
        let sha = ledger::sha256_file(&file).unwrap();
        let done = after.then(|| posted(&file));
        let name = format!("{UPLOADS_PREFIX}{sha}");
        ctx.vault = std::sync::Arc::new(Changing {
            inner: vault.clone(),
            entry: name.clone(),
            change: std::sync::Mutex::new(Some(Box::new(move |v| match done {
                Some(e) => ledger::save(v, UPLOADS_PREFIX, &e).unwrap(),
                None => drop(v.delete(&name).unwrap()),
            }))),
        });
        args.force = true;
        let e = posts::create_doc(&ctx, &args, &g).unwrap_err();
        assert_eq!(e.to_json()["error"]["reason"].as_str(), reason, "{e}");
        assert_eq!(e.message().contains("changed while"), reason.is_none());
        assert_eq!(g.state.borrow().opened, opened);
    }
}

/// A first try that fails has said on stderr only that another ledger may
/// hold the file. The one that resumes it says so in its document.
#[test]
fn a_resumed_upload_still_lists_what_an_ownerless_ledger_holds() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let file = video_file(&dir, "clip.mp4", 1000);
    let lost = entry(&file, None, Some("vid00000010"));
    ledger::save(vault.as_ref(), "lost/upload/", &lost).unwrap();
    let g = FakeGoogle::new();
    g.state.borrow_mut().unreachable = true;
    posts::create_doc(&ctx, &create_args(&file), &g).unwrap_err();
    g.state.borrow_mut().unreachable = false;
    let doc = posts::create_doc(&ctx, &create_args(&file), &g).unwrap();
    assert_eq!(doc["resumed"], true);
    assert_eq!(
        doc["ownerless_uploads"],
        serde_json::json!([{ "storage_name": "lost", "video_id": "vid00000010" }])
    );
}

/// An upload begun with `--again` beside a lost ledger that says the file was
/// posted is finished by the same command without the flag.
#[test]
fn an_open_upload_is_resumed_beside_a_posted_one_in_a_lost_ledger() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let file = video_file(&dir, "clip.mp4", 1000);
    let posted = entry(&file, Some(CHANNEL), Some("vid00000010"));
    ledger::save(vault.as_ref(), "lost/upload/", &posted).unwrap();
    let g = FakeGoogle::new();
    let mut args = create_args(&file);
    let e = posts::create_doc(&ctx, &args, &g).unwrap_err();
    assert_eq!(e.to_json()["error"]["reason"], "already_posted");
    args.again = true;
    g.state.borrow_mut().unreachable = true;
    posts::create_doc(&ctx, &args, &g).unwrap_err();
    g.state.borrow_mut().unreachable = false;
    args.again = false;
    let doc = posts::create_doc(&ctx, &args, &g).unwrap();
    assert_eq!(doc["resumed"], true);
    assert_eq!(g.state.borrow().opened, 1);
}

/// Of two lost ledgers with the file, the one that says it was posted is
/// listed, as it is the one `posts create` refuses with. Its row says where it
/// is kept.
#[test]
fn a_posted_entry_is_listed_before_one_only_begun() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let file = video_file(&dir, "clip.mp4", 1000);
    let own = video_file(&dir, "own.mp4", 2000);
    let v = vault.as_ref();
    ledger::save(v, UPLOADS_PREFIX, &entry(&own, Some(CHANNEL), None)).unwrap();
    let doc = posts::uploads_doc(&ctx).unwrap();
    let (rows, lost) = posts::upload_rows(&doc);
    assert!(!lost && rows[0].get("storage_name").is_none());

    ledger::save(v, "lost1/upload/", &entry(&file, Some(CHANNEL), None)).unwrap();
    let posted = entry(&file, Some(CHANNEL), Some("vid00000010"));
    ledger::save(v, "lost2/upload/", &posted).unwrap();
    let doc = posts::uploads_doc(&ctx).unwrap();
    let items = doc["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[1]["storage_name"], "lost2");
    assert_eq!(items[1]["video_id"], "vid00000010");
    let (rows, lost) = posts::upload_rows(&doc);
    assert!(lost);
    assert_eq!(rows[0]["storage_name"], "");
    assert_eq!(rows[1]["storage_name"], "lost2");
}

/// Only a record of this channel refuses; one of another channel, or one that
/// names none, does not, and neither does anything with `--again`.
#[test]
fn a_lost_ledger_refuses_only_what_went_to_this_channel() {
    let change = |ctx: &Ctx, sha: &str, change: fn(&mut ledger::Entry)| {
        let v = ctx.vault.as_ref();
        let mut e = ledger::load(v, UPLOADS_PREFIX, sha).unwrap().unwrap();
        change(&mut e);
        ledger::save(v, UPLOADS_PREFIX, &e).unwrap();
    };
    type Case = (fn(&mut ledger::Entry), bool, bool, Option<&'static str>);
    let cases: [Case; 5] = [
        (|_| {}, false, true, Some("already_posted")),
        (|_| {}, true, false, None),
        (|e| e.channel = None, false, false, None),
        (
            |e| e.channel = Some("UCtestchannel00000000002".into()),
            false,
            false,
            None,
        ),
        // Begun and not finished: refused, but it is not known as posted.
        (
            |e| {
                e.video_id = None;
                e.session = Some("https://example.com/session".into());
            },
            false,
            true,
            Some("upload_unfinished"),
        ),
    ];
    for (edit, again, refused, reason) in cases {
        let dir = temp_dir();
        let file = video_file(&dir, "clip.mp4", 1000);
        let (ctx, _) = lost_config(&dir, &file);
        change(&ctx, &ledger::sha256_file(&file).unwrap(), edit);
        // Listed only as this channel's own.
        let doc = posts::uploads_doc(&ctx).unwrap();
        let listed = doc["items"].as_array().unwrap().len();
        assert_eq!(listed, usize::from(refused || again));
        let mut args = create_args(&file);
        args.again = again;
        let g = FakeGoogle::new();
        let unnamed = ledger::load(
            ctx.vault.as_ref(),
            UPLOADS_PREFIX,
            &ledger::sha256_file(&file).unwrap(),
        )
        .unwrap()
        .unwrap();
        // With nobody to ask it ends there, before the vault is read.
        args.force = false;
        let e = posts::create_doc(&ctx, &args, &g).unwrap_err();
        assert_eq!(e.exit_code(), 6, "{e}");
        args.force = true;
        match posts::create_doc(&ctx, &args, &g) {
            Ok(doc) => {
                assert!(!refused);
                let said = match unnamed.channel {
                    None => serde_json::json!([
                        { "storage_name": "work", "video_id": unnamed.video_id }
                    ]),
                    Some(_) => serde_json::json!([]),
                };
                assert_eq!(doc["ownerless_uploads"], said);
            }
            Err(e) => {
                assert!(refused, "{e}");
                assert_eq!(e.to_json()["error"]["reason"].as_str(), reason);
            }
        }
        assert_eq!(g.state.borrow().opened, usize::from(!refused));
    }
}

#[test]
fn printed_commands_name_the_profile_and_remove_a_damaged_record() {
    let dir = temp_dir();
    let (ctx, vault) = signed_in(&dir);
    let file = video_file(&dir, "clip.mp4", 1000);
    let sha = ledger::sha256_file(&file).unwrap();
    vault
        .write(&format!("{UPLOADS_PREFIX}{sha}"), &Secret::new("{nope"))
        .unwrap();
    let e = posts::create_doc(&ctx, &create_args(&file), &FakeGoogle::new()).unwrap_err();
    let shown = e.to_json().to_string();
    assert!(
        shown.contains(&format!("youtube --profile work posts forget {sha}")),
        "{shown}"
    );
    posts::forget(&ctx, &sha, false, true).unwrap();
    assert!(!vault.contains(&format!("{UPLOADS_PREFIX}{sha}")).unwrap());
}

#[test]
fn edit_previews_then_updates_once_and_verifies() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    let edit = |dry, force| posts::edit(&ctx, "vid00000002", "New description", dry, force, &g);
    assert_eq!(edit(false, false).unwrap_err().exit_code(), 6);
    assert_eq!(edit(true, false).unwrap()["verified"], false);
    assert_eq!(g.count("PUT", "/videos"), 0);
    assert_eq!(edit(false, true).unwrap()["verified"], true);
    assert_eq!(g.count("GET", "/videos"), 4);
    assert_eq!(edit(false, true).unwrap()["changed"], false);
    assert_eq!(g.count("PUT", "/videos"), 1);
}

#[test]
fn video_edits_verify_uncertain_results_and_preserve_the_snippet() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    for stale in [1, 3] {
        let g = FakeGoogle::new();
        {
            let mut st = g.state.borrow_mut();
            st.stale_video_reads = stale;
            st.lose_video_response = stale == 1;
            st.videos[0]["snippet"]["tags"] = serde_json::json!(["scene"]);
            st.videos[0]["snippet"]["defaultLanguage"] = serde_json::json!("en");
        }
        let result = posts::edit(&ctx, "vid00000002", "New", false, true, &g);
        if stale == 1 {
            assert_eq!(result.unwrap()["verified"], true);
        } else {
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 5);
            assert!(e
                .message()
                .contains("--profile work posts get vid00000002 --json"));
        }
        assert_eq!(g.count("PUT", "/videos"), 1);
        let st = g.state.borrow();
        assert_eq!(st.videos[0]["snippet"]["tags"][0], "scene");
        assert_eq!(st.videos[0]["snippet"]["defaultLanguage"], "en");
    }
    let g = FakeGoogle::new();
    g.state.borrow_mut().competing_tags = true;
    posts::edit(&ctx, "vid00000002", "Changed", false, true, &g).unwrap();
    assert_eq!(g.state.borrow().videos[0]["snippet"]["tags"][0], "newer");
    let g = FakeGoogle::new();
    g.state.borrow_mut().competing_description = true;
    assert!(posts::edit(&ctx, "vid00000002", "New", false, true, &g).is_err());
    assert_eq!(g.count("PUT", "/videos"), 0);
}

#[test]
fn edit_preview_omits_an_absent_description() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    g.state.borrow_mut().videos[0]["snippet"]
        .as_object_mut()
        .unwrap()
        .remove("description");
    let doc = posts::edit(&ctx, "vid00000002", "New", true, false, &g).unwrap();
    assert!(doc.get("before").is_none());
    let clear = posts::edit(&ctx, "vid00000002", "", false, true, &g).unwrap();
    assert_eq!(clear["changed"], false);
    assert_eq!(clear["verified"], true);
    assert!(clear.get("before").is_none());
    assert_eq!(g.count("PUT", "/videos"), 0);
    posts::edit(&ctx, "vid00000002", "New", false, true, &g).unwrap();
    let cleared = posts::edit(&ctx, "vid00000002", "", false, true, &g).unwrap();
    assert_eq!(cleared["verified"], true);
    assert_eq!(cleared["before"], "New");
    assert_eq!(g.count("PUT", "/videos"), 2);
}

#[test]
fn studio_checks_channel_and_owner_before_reporting() {
    use serde_json::json;
    use youtube::commands::studio::{channel_doc, check_doc};
    let (ctx, _) = signed_in(&temp_dir());
    let g = FakeGoogle::new();
    for (value, want) in [
        ("allowed", json!(true)),
        ("eligible", json!(false)),
        ("disallowed", json!(false)),
        ("longUploadsUnspecified", Value::Null),
    ] {
        g.state.borrow_mut().channel["status"]["longUploadsStatus"] = json!(value);
        let report = channel_doc(&ctx, &g).unwrap();
        assert_eq!(
            report.get("can_upload_over_15_minutes").is_none(),
            want.is_null()
        );
        assert_eq!(report["can_upload_over_15_minutes"], want);
        assert_eq!(report["verification_url"].is_string(), value == "eligible");
    }
    let id = "vid00000002";
    {
        let mut st = g.state.borrow_mut();
        let v = &mut st.videos[0];
        v["fileDetails"] = json!({"fileSize":"4567","videoStreams":[{"widthPixels":1920,"heightPixels":1080}],"audioStreams":[{"channelCount":2}]});
        v["processingDetails"] = json!({"processingStatus":"processing","processingProgress":{"partsTotal":"12","partsProcessed":"2","timeLeftMs":"456"}});
        v["status"]["privacyStatus"] = json!("private");
        v["status"]["publishAt"] = json!("2099-01-01T00:00:00Z");
        v["suggestions"] = json!({"processingWarnings":["audioCodec"]});
    }
    let report = check_doc(&ctx, id, None, &g).unwrap();
    assert_eq!(report["visibility"], "private");
    assert_eq!(report["scheduled_at"], "2099-01-01T00:00:00Z");
    assert_eq!(report["processing_status"], "processing");
    assert_eq!(report["source"]["height"], 1080);
    assert_eq!(report["source"]["audio_channels"], 2);
    assert_eq!(report["source"]["bytes"], 4567);
    assert_eq!(report["processing_warnings"][0], "audioCodec");
    assert_eq!(report.get("upload_evidence"), Some(&Value::Null));
    assert!(report.get("failure_reason").is_none());
    assert_eq!(
        report["processing_progress"],
        json!({"parts_total":12,"parts_processed":2,"time_left_ms":456})
    );
    assert_eq!(report["manual_checks"].as_array().unwrap().len(), 3);
    assert_eq!(
        report["studio_url"],
        "https://studio.youtube.com/video/vid00000002/edit"
    );
    assert_eq!(
        check_doc(&ctx, "vid00000000", None, &g)
            .unwrap_err()
            .exit_code(),
        4
    );
    for value in [Value::Null, json!("other")] {
        g.state.borrow_mut().videos[0]["snippet"]["channelId"] = value;
        assert_eq!(check_doc(&ctx, id, None, &g).unwrap_err().exit_code(), 4);
    }
    g.state.borrow_mut().channel["id"] = json!("other");
    assert_eq!(channel_doc(&ctx, &g).unwrap_err().exit_code(), 3);
    assert_eq!(check_doc(&ctx, id, None, &g).unwrap_err().exit_code(), 3);
    assert!(g
        .state
        .borrow()
        .requests
        .iter()
        .all(|(m, _, _, _)| m == "GET"));
}

#[test]
fn studio_only_reports_a_submission_with_matching_upload_metadata() {
    use youtube::commands::studio::check_doc;
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = FakeGoogle::new();
    let path = dir.join("draft.json");
    let mut args = create_args(&video_file(&dir, "clip.mp4", 1234));
    args.dry_run = true;
    args.synthetic_media = true;
    let mut draft = posts::create_doc(&ctx, &args, &g).unwrap();
    std::fs::write(&path, "{}").unwrap();
    assert_eq!(
        check_doc(&ctx, "vid00000002", Some(&path), &g)
            .unwrap_err()
            .exit_code(),
        2
    );
    assert_eq!(g.calls(), 0);
    std::fs::write(&path, draft.to_string()).unwrap();
    args.dry_run = false;
    let video = posts::create_doc(&ctx, &args, &g).unwrap();
    let id = video["id"].as_str().unwrap();
    let proof = |id| check_doc(&ctx, id, Some(&path), &g).unwrap()["upload_evidence"].clone();
    assert_eq!(proof(id)["metadata_digest"], "matched");
    assert_eq!(proof(id)["synthetic_media_submitted"], true);
    assert_eq!(proof("vid00000002")["metadata_digest"], "unavailable");
    draft["request"]["status"]["containsSyntheticMedia"] = Value::Bool(false);
    std::fs::write(&path, draft.to_string()).unwrap();
    assert_eq!(proof(id)["metadata_digest"], "mismatch");
    assert!(proof(id).get("synthetic_media_submitted").is_none());
}

#[test]
fn studio_opens_only_an_owned_video_on_request() {
    use youtube::{cli::StudioCmd, commands::studio};
    let (mut ctx, _) = signed_in(&temp_dir());
    let g = FakeGoogle::new();
    let cmd = |open| StudioCmd::Check {
        id: "vid00000002".into(),
        draft: None,
        open,
    };
    ctx.open = Box::new(|_| panic!("unexpected browser request"));
    studio::run(&ctx, &cmd(false), &g).unwrap();
    g.state.borrow_mut().videos[0]["snippet"]["channelId"] = Value::Null;
    assert!(studio::run(&ctx, &cmd(true), &g).is_err());
    g.state.borrow_mut().videos[0]["snippet"]["channelId"] = Value::String(CHANNEL.into());
    ctx.open = Box::new(|url| url == "https://studio.youtube.com/video/vid00000002/edit");
    studio::run(&ctx, &cmd(true), &g).unwrap();
    ctx.open = Box::new(|_| false);
    assert!(studio::run(&ctx, &cmd(true), &g).is_err());
}

#[test]
fn title_edits_preserve_other_fields_and_refuse_competing_edits() {
    let (ctx, _) = signed_in(&temp_dir());
    let g = FakeGoogle::new();
    let edit = |title, desc, dry, force| {
        posts::edit_fields(&ctx, "vid00000002", title, desc, dry, force, &g)
    };
    let too_long = "t".repeat(101);
    for title in [None, Some(" "), Some("<bad>"), Some(too_long.as_str())] {
        assert_eq!(edit(title, None, true, false).unwrap_err().exit_code(), 2);
    }
    let title = Some("New title");
    assert_eq!(edit(title, None, false, false).unwrap_err().exit_code(), 6);
    assert_eq!(g.calls(), 0);
    let preview = edit(title, None, true, false).unwrap();
    assert_eq!(preview.as_object().unwrap().keys().next().unwrap(), "id");
    assert_eq!(preview["previous_title"], "Test short two");
    assert_eq!(preview["title"], "New title");
    assert!(preview["description"].is_string());
    assert_eq!(g.count("PUT", "/videos"), 0);
    g.state.borrow_mut().competing_description = true;
    let changed = edit(title, None, false, true).unwrap();
    assert_eq!(changed["verified"], true);
    assert_eq!(changed["description"], "Changed elsewhere");
    let saved = g.state.borrow().videos[0].clone();
    assert_eq!(saved["snippet"]["description"], "Changed elsewhere");
    assert_eq!(saved["snippet"]["title"], "New title");
    assert_eq!(saved["snippet"]["tags"][0], "pixoo");
    assert_eq!(edit(title, None, false, true).unwrap()["changed"], false);
    assert_eq!(g.count("PUT", "/videos"), 1);
    g.state.borrow_mut().competing_description = false;
    g.state.borrow_mut().competing_title = true;
    assert_eq!(
        edit(Some("Another"), Some("Both"), false, true)
            .unwrap_err()
            .exit_code(),
        2
    );
    assert_eq!(g.count("PUT", "/videos"), 1);
    g.state.borrow_mut().competing_title = false;
    let both = edit(Some("Another"), Some("Both"), false, true).unwrap();
    assert_eq!(both["title"], "Another");
    assert_eq!(both["description"], "Both");
    assert_eq!(both["verified"], true);
    assert_eq!(g.count("PUT", "/videos"), 2);
}

#[test]
fn concurrent_edits_keep_both_changes() {
    use std::sync::{Barrier, Mutex};
    struct Writer<'a> {
        google: &'a Mutex<FakeGoogle>,
        initial: &'a Barrier,
        reads: std::cell::Cell<u32>,
    }
    impl Transport for Writer<'_> {
        async fn send(&self, req: HttpRequest) -> Result<HttpResponse, CliError> {
            let answer = self.google.lock().unwrap().answer(&req);
            if req.method == "GET" && req.url.contains("/videos?") {
                self.reads.set(self.reads.get() + 1);
                // Both callers saw the same original. Delay the first write
                // so a second unlocked refresh would race it.
                match self.reads.get() {
                    1 => {
                        self.initial.wait();
                    }
                    2 => std::thread::sleep(std::time::Duration::from_millis(50)),
                    _ => {}
                }
            }
            answer
        }
    }
    let google = Mutex::new(FakeGoogle::new());
    let initial = Barrier::new(2);
    let dir = temp_dir();
    std::thread::scope(|scope| {
        for (title, description) in [(Some("New title"), None), (None, Some("New description"))] {
            let client = Writer {
                google: &google,
                initial: &initial,
                reads: 0.into(),
            };
            let lock = dir.join("refresh.lock");
            scope.spawn(move || {
                let (mut ctx, _) = signed_in(&temp_dir());
                ctx.lock = pk_cli_auth::refresh_lock::RefreshLock::at(lock);
                posts::edit_fields(
                    &ctx,
                    "vid00000002",
                    title,
                    description,
                    false,
                    true,
                    &client,
                )
                .unwrap();
                assert_eq!(client.reads.get(), 3);
            });
        }
    });
    let snippet = google.into_inner().unwrap().state.into_inner().videos[0]["snippet"].clone();
    assert_eq!(snippet["title"], "New title");
    assert_eq!(snippet["description"], "New description");
}

fn staged_google() -> FakeGoogle {
    let g = FakeGoogle::new();
    g.state.borrow_mut().videos[0]["status"] = serde_json::json!({
        "privacyStatus":"private","uploadStatus":"processed","license":"creativeCommon",
        "embeddable":false,"publicStatsViewable":true,"selfDeclaredMadeForKids":false
    });
    g
}

#[test]
fn scheduling_is_idempotent_and_verifies_a_lost_response() {
    let (ctx, _) = signed_in(&temp_dir());
    let g = staged_google();
    let schedule = |at, dry, force| {
        youtube::commands::release::schedule(&ctx, "vid00000002", at, dry, force, &g)
    };
    let at = "2099-02-01T08:00:00-05:00";
    let past = schedule("1990-01-01T00:00Z", true, false).unwrap_err();
    assert_eq!(past.exit_code(), 2);
    assert!(past.remedy().unwrap().contains("Studio"));
    assert!(!past.to_string().contains("--privacy"));
    assert_eq!(schedule(at, false, false).unwrap_err().exit_code(), 6);
    assert_eq!(g.calls(), 0);
    let preview = schedule(at, true, false).unwrap();
    assert_eq!(preview["scheduled_at"], "2099-02-01T13:00:00Z");
    assert_eq!(preview["verified"], false);
    assert_eq!(g.count("PUT", "/videos"), 0);
    g.state.borrow_mut().lose_video_response = true;
    g.state.borrow_mut().stale_video_reads = 1;
    assert_eq!(schedule(at, false, true).unwrap()["verified"], true);
    assert_eq!(
        schedule("2099-02-01T13:00:00Z", false, true).unwrap()["changed"],
        false
    );
    assert!(schedule("2099-02-02T13:00:00Z", false, true).is_err());
    assert_eq!(g.count("PUT", "/videos"), 1);
    let status = &g.state.borrow().videos[0]["status"];
    assert_eq!(status["license"], "creativeCommon");
    assert_eq!(status["privacyStatus"], "private");
    assert_eq!(status["embeddable"], false);
    assert_eq!(status["publicStatsViewable"], true);
}

#[test]
fn release_checks_owner_privacy_processing_and_complete_settings() {
    let (ctx, _) = signed_in(&temp_dir());
    for (part, key, value) in [
        ("snippet", "channelId", "foreign"),
        ("status", "privacyStatus", "unlisted"),
        ("status", "uploadStatus", "uploaded"),
        ("status", "embeddable", "invalid"),
    ] {
        let g = staged_google();
        g.state.borrow_mut().videos[0][part][key] = Value::from(value);
        assert!(youtube::commands::release::schedule(
            &ctx,
            "vid00000002",
            "2099-01-01T16:00Z",
            false,
            true,
            &g
        )
        .is_err());
        assert_eq!(g.count("PUT", "/videos"), 0);
    }
}

#[test]
fn thumbnail_checks_input_and_sends_one_binary_body() {
    let dir = temp_dir();
    let (ctx, _) = signed_in(&dir);
    let g = staged_google();
    let path = dir.join("image.jpg");
    let set = |dry, force| {
        youtube::commands::release::thumbnail(&ctx, "vid00000002", &path, dry, force, &g)
    };
    std::fs::write(&path, b"not a cover").unwrap();
    assert!(set(true, false).is_err());
    std::fs::write(&path, [255, 216, 255, 1, 255, 217]).unwrap();
    assert_eq!(set(false, false).unwrap_err().exit_code(), 6);
    assert_eq!(g.calls(), 0);
    assert_eq!(set(true, false).unwrap()["accepted"], false);
    assert_eq!(g.count("POST", "/thumbnails/set"), 0);
    let doc = set(false, true).unwrap();
    assert_eq!(doc["accepted"], true);
    assert_eq!(doc["sha256"], ledger::sha256_file(&path).unwrap());
    g.state.borrow_mut().videos[0]["snippet"]["channelId"] = Value::Null;
    assert!(set(false, true).is_err());
    assert_eq!(g.count("POST", "/thumbnails/set"), 1);
    let g = staged_google();
    g.state.borrow_mut().lose_thumbnail = true;
    let err = youtube::commands::release::thumbnail(&ctx, "vid00000002", &path, false, true, &g)
        .unwrap_err();
    assert!(err.remedy().unwrap().contains("Inspect Studio"));
    assert_eq!(g.count("POST", "/thumbnails/set"), 1);
}

#[test]
fn playlists_are_private_checked_and_recovered_without_repeat_inserts() {
    use youtube::cli::{PlaylistWrite, PlaylistsCmd::*};
    let g = FakeGoogle::new();
    let (ctx, _) = signed_in(&temp_dir());
    let run = |cmd| youtube::commands::playlists::document(&ctx, &cmd, &g);
    let create = |dry_run, force| CreatePrivate {
        title: "Samples".into(),
        description: "Demo".into(),
        write: PlaylistWrite { dry_run, force },
    };
    let add = |dry_run, force| Add {
        playlist: "PLtest".into(),
        video: "vid00000002".into(),
        write: PlaylistWrite { dry_run, force },
    };
    assert_eq!(run(create(false, false)).unwrap_err().exit_code(), 6);
    assert_eq!(run(add(false, false)).unwrap_err().exit_code(), 6);
    assert_eq!(g.calls(), 0);
    assert_eq!(run(add(true, false)).unwrap_err().exit_code(), 4);
    assert_eq!(run(create(true, false)).unwrap()["changed"], true);
    assert_eq!(g.count("POST", "/playlists"), 0);
    assert_eq!(run(List { limit: Some(0) }).unwrap_err().exit_code(), 2);
    g.state.borrow_mut().hidden_collection_reads = 1;
    g.state.borrow_mut().empty_insert = true;
    let created = run(create(false, true)).unwrap();
    assert_eq!(created["id"], "PLtest");
    assert_eq!(created["verified"], true);
    assert_eq!(
        run(List { limit: None }).unwrap()["items"][0]["privacy"],
        "private"
    );
    assert_eq!(run(create(false, true)).unwrap()["changed"], false);
    assert_eq!(g.count("POST", "/playlists"), 1);
    assert_eq!(run(add(true, false)).unwrap()["changed"], true);
    assert_eq!(g.count("POST", "/playlistItems"), 0);
    g.state.borrow_mut().empty_insert = false;
    g.state.borrow_mut().lose_insert = true;
    let added = run(add(false, true)).unwrap();
    assert_eq!(added["verified"], true);
    assert_eq!(added["id"], "member");
    assert_eq!(run(add(false, true)).unwrap()["changed"], false);
    assert_eq!(g.count("POST", "/playlistItems"), 1);
    g.state.borrow_mut().videos[0]["snippet"]["channelId"] = Value::from("foreign");
    assert_eq!(run(add(false, true)).unwrap_err().exit_code(), 4);
    g.state.borrow_mut().collections[0]["status"]["privacyStatus"] = Value::from("public");
    assert_eq!(run(add(false, true)).unwrap_err().exit_code(), 2);
    assert_eq!(run(create(false, true)).unwrap_err().exit_code(), 2);
    assert_eq!(g.count("POST", "/playlists"), 1);
    assert_eq!(g.count("POST", "/playlistItems"), 1);
}

#[test]
fn stale_playlist_reads_never_authorize_another_insert() {
    use youtube::cli::{PlaylistWrite, PlaylistsCmd::*};
    let g = FakeGoogle::new();
    let dir = temp_dir();
    let run = |cmd| {
        let (ctx, _) = signed_in(&dir);
        youtube::commands::playlists::document(&ctx, &cmd, &g)
    };
    let write = || PlaylistWrite {
        dry_run: false,
        force: true,
    };
    let create = || CreatePrivate {
        title: "Samples".into(),
        description: "Demo".into(),
        write: write(),
    };
    let add = || Add {
        playlist: "PLtest".into(),
        video: "vid00000002".into(),
        write: write(),
    };
    for bad in [
        serde_json::json!({}),
        serde_json::json!({"items":false}),
        serde_json::json!({"items":[],"nextPageToken":2}),
    ] {
        g.state.borrow_mut().bad_page = Some(bad);
        assert_eq!(run(create()).unwrap_err().exit_code(), 5);
    }
    assert_eq!(g.count("POST", "/playlists"), 0);
    g.state.borrow_mut().bad_page = None;
    g.state.borrow_mut().lose_insert = true;
    g.state.borrow_mut().hidden_collection_reads = 30;
    for _ in 0..2 {
        assert_eq!(run(create()).unwrap_err().exit_code(), 5);
    }
    assert_eq!(g.count("POST", "/playlists"), 1);
    g.state.borrow_mut().hidden_collection_reads = 0;
    assert_eq!(run(create()).unwrap()["changed"], false);
    g.state.borrow_mut().hidden_member_reads = 30;
    for _ in 0..2 {
        assert_eq!(run(add()).unwrap_err().exit_code(), 5);
    }
    assert_eq!(g.count("POST", "/playlistItems"), 1);
    g.state.borrow_mut().hidden_member_reads = 0;
    assert_eq!(run(add()).unwrap()["changed"], false);
    let mut second = g.state.borrow().collections[0].clone();
    second["id"] = Value::from("PLsecond");
    g.state.borrow_mut().collections.push(second);
    let result = run(List { limit: Some(1) }).unwrap();
    assert_eq!(result["more"], true);
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
}

#[test]
fn lost_schedule_cannot_be_replaced_while_reads_lag() {
    let dir = temp_dir();
    let g = staged_google();
    g.state.borrow_mut().lose_video_response = true;
    g.state.borrow_mut().stale_video_reads = 30;
    let run = |at, dry| {
        let (ctx, _) = signed_in(&dir);
        youtube::commands::release::schedule(&ctx, "vid00000002", at, dry, !dry, &g)
    };
    let first = "2099-02-01T13:00:00Z";
    let second = "2099-02-02T13:00:00Z";
    for (at, dry) in [
        (first, false),
        (second, true),
        (second, false),
        (first, false),
    ] {
        let e = run(at, dry).unwrap_err();
        assert_eq!(
            e.reason(),
            Some(pk_cli_core::Reason::Provider("schedule_pending"))
        );
        assert!(e.remedy().unwrap().contains("Inspect Studio"));
    }
    g.state.borrow_mut().stale_video_reads = 0;
    assert_eq!(run(second, false).unwrap_err().exit_code(), 2);
    assert_eq!(run(first, false).unwrap()["changed"], false);
    assert_eq!(g.count("PUT", "/videos"), 1);
    assert!(!std::fs::read_dir(dir).unwrap().any(|e| e
        .unwrap()
        .path()
        .extension()
        .is_some_and(|v| v == "pending")));
}

#[test]
fn playlist_rejections_release_the_marker_but_bad_readbacks_keep_it() {
    use youtube::cli::{PlaylistWrite, PlaylistsCmd};
    let g = FakeGoogle::new();
    let (ctx, _) = signed_in(&temp_dir());
    let create = |dry_run| {
        youtube::commands::playlists::document(
            &ctx,
            &PlaylistsCmd::CreatePrivate {
                title: "Samples".into(),
                description: String::new(),
                write: PlaylistWrite {
                    dry_run,
                    force: !dry_run,
                },
            },
            &g,
        )
    };
    g.state.borrow_mut().reject_insert = true;
    let e = create(false).unwrap_err();
    assert_eq!(
        e.reason(),
        Some(pk_cli_core::Reason::Provider("rate_limited"))
    );
    assert!(e.to_string().contains("429"));
    g.state.borrow_mut().reject_insert = false;
    g.state.borrow_mut().hidden_collection_reads = 30;
    let pending = Some(pk_cli_core::Reason::Provider("playlist_change_pending"));
    for dry in [false, true, false] {
        let e = create(dry).unwrap_err();
        assert_eq!(e.reason(), pending);
        assert!(e.remedy().unwrap().contains("Inspect Studio"));
    }
    g.state.borrow_mut().hidden_collection_reads = 0;
    g.state.borrow_mut().collections[0]["snippet"]["description"] = Value::Bool(false);
    assert_eq!(create(false).unwrap_err().exit_code(), 5);
    g.state.borrow_mut().hidden_collection_reads = 30;
    assert_eq!(create(false).unwrap_err().reason(), pending);
    g.state.borrow_mut().hidden_collection_reads = 0;
    g.state.borrow_mut().collections[0]["snippet"]["description"] = Value::from("");
    assert_eq!(create(false).unwrap()["changed"], false);
    assert_eq!(g.count("POST", "/playlists"), 2);
}

#[test]
fn a_last_minute_schedule_can_be_reconciled_but_never_written() {
    let (mut ctx, _) = signed_in(&temp_dir());
    let g = staged_google();
    let at = "2099-02-01T13:00:00Z";
    let run =
        |c: &Ctx, dry| youtube::commands::release::schedule(c, "vid00000002", at, dry, !dry, &g);
    ctx.now = || "2099-02-01T12:59:01Z".parse().unwrap();
    for dry in [true, false] {
        assert_eq!(run(&ctx, dry).unwrap_err().exit_code(), 2);
    }
    assert_eq!(g.count("PUT", "/videos"), 0);
    ctx.now = || "2099-02-01T12:58:55Z".parse().unwrap();
    g.state.borrow_mut().lose_video_response = true;
    g.state.borrow_mut().stale_video_reads = 30;
    assert_eq!(
        run(&ctx, false).unwrap_err().reason(),
        Some(pk_cli_core::Reason::Provider("schedule_pending"))
    );
    ctx.now = || "2099-02-01T12:59:01Z".parse().unwrap();
    g.state.borrow_mut().stale_video_reads = 0;
    assert_eq!(run(&ctx, true).unwrap()["changed"], false);
    assert_eq!(run(&ctx, false).unwrap()["verified"], true);
    assert_eq!(g.count("PUT", "/videos"), 1);
    assert!(!std::fs::read_dir(ctx.lock.path().parent().unwrap())
        .unwrap()
        .any(|e| e
            .unwrap()
            .path()
            .extension()
            .is_some_and(|v| v == "pending")));
}

#[test]
fn a_slow_renewal_cannot_replay_a_schedule_too_late() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RENEWED: AtomicBool = AtomicBool::new(false);
    struct SlowRenewal(FakeGoogle);
    impl Transport for SlowRenewal {
        async fn send(&self, request: HttpRequest) -> Result<HttpResponse, CliError> {
            if request.method == "PUT" && self.0.count("PUT", "/videos") == 0 {
                self.0.state.borrow_mut().refuse_next = true;
            }
            if request.url.ends_with("/token") {
                RENEWED.store(true, Ordering::SeqCst);
            }
            self.0.send(request).await
        }
    }
    let g = SlowRenewal(staged_google());
    let (mut ctx, _) = signed_in(&temp_dir());
    ctx.now = || {
        let clock = if RENEWED.load(Ordering::SeqCst) {
            "2099-02-01T12:59:01Z"
        } else {
            "2099-02-01T12:58:59Z"
        };
        clock.parse().unwrap()
    };
    let run = |at| youtube::commands::release::schedule(&ctx, "vid00000002", at, false, true, &g);
    assert_eq!(run("2099-02-01T13:00:00Z").unwrap_err().exit_code(), 2);
    assert!(RENEWED.load(Ordering::SeqCst));
    assert_eq!(g.0.count("PUT", "/videos"), 1);
    assert!(g.0.state.borrow().videos[0]["status"]
        .get("publishAt")
        .is_none());
    // The only dispatched request was rejected, so a later proposal is safe.
    assert_eq!(run("2099-02-01T14:00:00Z").unwrap()["verified"], true);
    assert_eq!(g.0.count("PUT", "/videos"), 2);
}

#[test]
fn a_rejected_write_followed_by_failed_renewal_leaves_no_marker() {
    use youtube::cli::{PlaylistWrite, PlaylistsCmd};
    struct Refused(FakeGoogle, std::cell::Cell<bool>);
    impl Transport for Refused {
        async fn send(&self, req: HttpRequest) -> Result<HttpResponse, CliError> {
            if self.1.get() && req.url.ends_with("/token") {
                return Ok(HttpResponse::new(
                    503,
                    r#"{"error":"temporarily_unavailable"}"#,
                ));
            }
            if self.1.get() && (req.method == "PUT" || req.method == "POST") {
                self.0.state.borrow_mut().refuse_next = true;
            }
            self.0.send(req).await
        }
    }
    for schedule in [true, false] {
        let (ctx, _) = signed_in(&temp_dir());
        let g = Refused(staged_google(), std::cell::Cell::new(true));
        let run = |t: &Refused| {
            if schedule {
                youtube::commands::release::schedule(
                    &ctx,
                    "vid00000002",
                    "2099-02-01T13:00:00Z",
                    false,
                    true,
                    t,
                )
            } else {
                youtube::commands::playlists::document(
                    &ctx,
                    &PlaylistsCmd::CreatePrivate {
                        title: "Samples".into(),
                        description: String::new(),
                        write: PlaylistWrite {
                            dry_run: false,
                            force: true,
                        },
                    },
                    t,
                )
            }
        };
        let err = run(&g).unwrap_err();
        assert_eq!(
            err.reason(),
            Some(pk_cli_core::Reason::Provider("write_not_applied")),
            "{err}"
        );
        assert!(
            err.to_string().contains("503") || err.to_string().contains("temporarily_unavailable"),
            "{err}"
        );
        let (method, path) = if schedule {
            ("PUT", "/videos")
        } else {
            ("POST", "/playlists")
        };
        assert_eq!(g.0.count(method, path), 1);
        assert!(!std::fs::read_dir(ctx.lock.path().parent().unwrap())
            .unwrap()
            .any(|e| e
                .unwrap()
                .path()
                .extension()
                .is_some_and(|v| v == "pending")));
        g.1.set(false);
        assert_eq!(run(&g).unwrap()["verified"], true);
        assert_eq!(g.0.count(method, path), 2);
    }
}
