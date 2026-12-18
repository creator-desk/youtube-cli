//! The YouTube Data API v3 calls the commands make, and YouTube's resources
//! mapped onto the shapes the family's social CLIs share (`post/v1`,
//! `comment-list/v1`, …; README, "Output"). Every read here costs 1 unit.

use pk_cli_core::transport::Transport;
use pk_cli_core::CliError;
pub use pk_cli_social::{mark_answered, Account, Comment, Post};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::google;
use crate::session::{Session, NO_CHANNEL};

pub const PLATFORM: &str = "youtube";

/// Ids per `videos.list` call, YouTube's maximum.
pub const VIDEOS_PER_CALL: usize = 50;

/// The longest a Short may run, in seconds (since 2024-10-15).
pub const SHORT_MAX_SECS: u64 = 180;

/// The signed-in account's channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChannelInfo {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    pub url: String,
    pub uploads: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscribers: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub videos: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub views: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
}

/// The channel as an item of social/v1's `account-list/v1`. Its three
/// counts are always present, `null` when not reported: YouTube reports no
/// `following`, and a channel may hide its subscriber count.
pub fn account(c: &ChannelInfo) -> Account {
    let mut a = Account::new(PLATFORM, c.id.clone(), c.title.clone());
    a.handle = c.handle.clone();
    a.url = Some(c.url.clone());
    a.followers = c.subscribers;
    a.posts = c.videos;
    if let Some(n) = c.views {
        a.extra.insert("views".into(), json!(n));
    }
    a
}

/// The parts `channels.list` reads for the channel. `brandingSettings`
/// holds the keywords, and is what `channel set` writes back.
pub const CHANNEL_PARTS: &str = "id,snippet,contentDetails,statistics,brandingSettings";

/// `channels.list mine=true`. An account with no channel is exit 3 with a
/// remedy: nothing can be posted until it has one.
pub fn my_channel<T: Transport>(s: &Session<'_, T>) -> Result<ChannelInfo, CliError> {
    channel_info(&my_channel_item(s)?)
}

/// The `channels.list mine=true` item, as YouTube sends it.
pub fn my_channel_item<T: Transport>(s: &Session<'_, T>) -> Result<Value, CliError> {
    channel_parts(s, CHANNEL_PARTS)
}

pub(crate) fn channel_parts<T: Transport>(
    s: &Session<'_, T>,
    parts: &str,
) -> Result<Value, CliError> {
    let v = s.get(
        "channels",
        &[("part", parts.into()), ("mine", "true".into())],
    )?;
    v["items"]
        .as_array()
        .and_then(|i| i.first())
        .cloned()
        .ok_or_else(|| {
            CliError::Auth("this Google account has no YouTube channel".into())
                .because(NO_CHANNEL)
                .with_remedy(
                    "create a channel for the account (youtube.com, Create a channel), or sign \
                     in as the account that owns the channel: `youtube --profile <NAME> auth login`",
                )
        })
}

/// `channels.update part=brandingSettings` with `body` (50 units). Not
/// retried: the caller reads the channel back.
pub fn update_branding<T: Transport>(s: &Session<'_, T>, body: &Value) -> Result<Value, CliError> {
    s.write(
        "PUT",
        "channels",
        &[("part", "brandingSettings".into())],
        body,
    )
}

pub fn channel_info(c: &Value) -> Result<ChannelInfo, CliError> {
    let id = text(&c["id"]).ok_or_else(|| missing("channels.list", "id"))?;
    let uploads = text(&c["contentDetails"]["relatedPlaylists"]["uploads"])
        .ok_or_else(|| missing("channels.list", "contentDetails.relatedPlaylists.uploads"))?;
    let hidden = c["statistics"]["hiddenSubscriberCount"] == true;
    let branding = crate::branding::Settings::read(c);
    Ok(ChannelInfo {
        url: google::channel_url(&id),
        title: text(&c["snippet"]["title"]).unwrap_or_default(),
        handle: text(&c["snippet"]["customUrl"]),
        subscribers: (!hidden)
            .then(|| count(&c["statistics"]["subscriberCount"]))
            .flatten(),
        videos: count(&c["statistics"]["videoCount"]),
        views: count(&c["statistics"]["viewCount"]),
        description: branding.description,
        keywords: branding.keywords,
        id,
        uploads,
    })
}

/// The ids in the uploads playlist, newest first, uploaded within
/// `since..=until` (`YYYY-MM-DD`, UTC), up to `limit`; whether more were
/// left. The playlist is in upload order, so paging stops at the first
/// upload before `since`.
pub fn upload_ids<T: Transport>(
    s: &Session<'_, T>,
    uploads: &str,
    since: Option<&str>,
    until: Option<&str>,
    limit: usize,
) -> Result<(Vec<String>, bool), CliError> {
    let mut ids = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..crate::session::MAX_PAGES {
        let mut q: Vec<(&str, String)> = vec![
            ("part", "snippet,contentDetails".into()),
            ("playlistId", uploads.to_string()),
            ("maxResults", "50".into()),
        ];
        if let Some(t) = &token {
            q.push(("pageToken", t.clone()));
        }
        let page = s.get("playlistItems", &q)?;
        for item in page["items"].as_array().into_iter().flatten() {
            let id = text(&item["contentDetails"]["videoId"])
                .ok_or_else(|| missing("playlistItems.list", "contentDetails.videoId"))?;
            let added = text(&item["snippet"]["publishedAt"]).unwrap_or_default();
            let day = added.get(..10).unwrap_or_default();
            if until.is_some_and(|u| !day.is_empty() && day > u) {
                continue;
            }
            if since.is_some_and(|f| !day.is_empty() && day < f) {
                return Ok((ids, false));
            }
            if ids.len() == limit {
                return Ok((ids, true));
            }
            ids.push(id);
        }
        match page["nextPageToken"].as_str().filter(|t| !t.is_empty()) {
            Some(t) => token = Some(t.to_string()),
            None => return Ok((ids, false)),
        }
    }
    Err(CliError::Upstream(format!(
        "YouTube kept paging the uploads playlist past {} pages",
        crate::session::MAX_PAGES
    )))
}

/// The parts `videos.list` reads for a post. `fileDetails` is the owner's
/// alone and says whether the video is vertical or square, which, with the
/// duration, is what makes it a Short.
pub const VIDEO_PARTS: &str = "snippet,status,statistics,contentDetails,fileDetails";

/// `videos.list` for `ids`, 50 at a time, in the order asked. An id YouTube
/// does not return (deleted, or not this channel's) is left out.
pub fn videos<T: Transport>(s: &Session<'_, T>, ids: &[String]) -> Result<Vec<Value>, CliError> {
    let mut out = Vec::new();
    for chunk in ids.chunks(VIDEOS_PER_CALL) {
        let v = s.get(
            "videos",
            &[
                ("part", VIDEO_PARTS.into()),
                ("id", chunk.join(",")),
                ("maxResults", "50".into()),
            ],
        )?;
        let items = v["items"].as_array().cloned().unwrap_or_default();
        for id in chunk {
            if let Some(found) = items.iter().find(|i| i["id"].as_str() == Some(id)) {
                out.push(found.clone());
            }
        }
    }
    Ok(out)
}

/// A `videos.list` item as a `post/v1`. YouTube's `publishedAt` is the
/// upload time while a video is private, so `published_at` is given only
/// for a public or unlisted one. YouTube reports no shares or saves: those
/// counts are `null`. Its own fields go in `extra`: `privacy`,
/// `upload_status`, `duration_seconds`.
pub fn post(v: &Value) -> Result<Post, CliError> {
    let id = text(&v["id"]).ok_or_else(|| missing("videos.list", "id"))?;
    let privacy = text(&v["status"]["privacyStatus"]).unwrap_or_else(|| "unknown".into());
    let duration = text(&v["contentDetails"]["duration"]).and_then(|d| iso_duration(&d));
    let kind = kind(duration, &v["fileDetails"]);
    let published = matches!(privacy.as_str(), "public" | "unlisted");
    let mut p = Post::new(PLATFORM, id.clone());
    p.url = Some(google::watch_url(&id, kind == Some("short")));
    p.published_at = published
        .then(|| text(&v["snippet"]["publishedAt"]))
        .flatten();
    p.scheduled_at = text(&v["status"]["publishAt"]);
    p.kind = kind.map(str::to_string);
    p.title = Some(text(&v["snippet"]["title"]).unwrap_or_default());
    p.caption = Some(text(&v["snippet"]["description"]).unwrap_or_default());
    p.visibility = Some(privacy.clone());
    p.labels = v["snippet"]["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(text)
        .collect();
    p.counts.views = count(&v["statistics"]["viewCount"]);
    p.counts.likes = count(&v["statistics"]["likeCount"]);
    p.counts.comments = count(&v["statistics"]["commentCount"]);
    let mut extra = Map::new();
    extra.insert("privacy".into(), json!(privacy));
    if let Some(u) = text(&v["status"]["uploadStatus"]) {
        extra.insert("upload_status".into(), json!(u));
    }
    if let Some(d) = duration {
        extra.insert("duration_seconds".into(), json!(d));
    }
    p.extra = extra;
    Ok(p)
}

/// A post's `extra` string field (`privacy`, `upload_status`).
pub fn extra<'a>(p: &'a Post, key: &str) -> Option<&'a str> {
    p.extra.get(key).and_then(Value::as_str)
}

/// `short` for a vertical or square video of 3 minutes or less, `video`
/// otherwise; `None` when YouTube has not said the frame size yet (a video
/// still processing). YouTube decides the same way and exposes no field.
pub fn kind(duration: Option<u64>, file_details: &Value) -> Option<&'static str> {
    let stream = file_details["videoStreams"].as_array()?.first()?;
    let w = stream["widthPixels"].as_u64()?;
    let h = stream["heightPixels"].as_u64()?;
    let rotated = matches!(
        stream["rotation"].as_str(),
        Some("clockwise" | "counterClockwise")
    );
    let (w, h) = if rotated { (h, w) } else { (w, h) };
    let secs = duration?;
    Some(if h >= w && secs <= SHORT_MAX_SECS {
        "short"
    } else {
        "video"
    })
}

/// An ISO 8601 duration as YouTube gives it (`PT1M5S`, `P1DT2H`), in
/// seconds. `None` for anything else.
pub fn iso_duration(d: &str) -> Option<u64> {
    let rest = d.strip_prefix('P')?;
    let (days, time) = match rest.split_once('T') {
        Some((d, t)) => (d, t),
        None => (rest, ""),
    };
    let mut total = 0u64;
    let mut take = |part: &str, units: &[(char, u64)]| -> Option<()> {
        let mut num = String::new();
        for c in part.chars() {
            if c.is_ascii_digit() {
                num.push(c);
            } else {
                let (_, secs) = units.iter().find(|(u, _)| *u == c)?;
                total = total.checked_add(num.parse::<u64>().ok()?.checked_mul(*secs)?)?;
                num.clear();
            }
        }
        num.is_empty().then_some(())
    };
    take(days, &[('W', 604_800), ('D', 86_400)])?;
    take(time, &[('H', 3600), ('M', 60), ('S', 1)])?;
    Some(total)
}

/// A `comment` resource as a `comment/v1`. `mine` is the signed-in
/// channel's id.
pub fn comment(c: &Value, video_id: &str, mine: &str) -> Result<Comment, CliError> {
    let id = text(&c["id"]).ok_or_else(|| missing("comments", "id"))?;
    let s = &c["snippet"];
    let author_channel = text(&s["authorChannelId"]["value"]);
    let mut out = Comment::new(
        PLATFORM,
        video_id,
        id.clone(),
        text(&s["authorDisplayName"]).unwrap_or_default(),
        text(&s["textDisplay"]).unwrap_or_default(),
    );
    out.yours = author_channel.as_deref() == Some(mine);
    out.author_id = author_channel;
    out.created_at = text(&s["publishedAt"]);
    out.likes = s["likeCount"].as_u64();
    out.url = Some(google::comment_url(video_id, &id));
    out.held_for_review = (s["moderationStatus"].as_str() == Some("heldForReview")).then_some(true);
    Ok(out)
}

/// A `commentThread` as its top-level comment with the replies YouTube
/// included (at most 5, oldest first), and how many replies there are.
pub fn thread(t: &Value, mine: &str) -> Result<(Comment, u64), CliError> {
    let s = &t["snippet"];
    let video = text(&s["videoId"]).ok_or_else(|| missing("commentThreads", "snippet.videoId"))?;
    let mut top = comment(&s["topLevelComment"], &video, mine)?;
    let total = s["totalReplyCount"].as_u64().unwrap_or(0);
    let mut replies = t["replies"]["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| comment(r, &video, mine))
        .collect::<Result<Vec<_>, _>>()?;
    oldest_first(&mut replies);
    top.replies = replies;
    Ok((top, total))
}

/// Replies in the order they were written. RFC 3339 times in UTC sort as
/// text; one without a time sorts first.
pub fn oldest_first(replies: &mut [Comment]) {
    replies.sort_by(|a, b| a.created_at.cmp(&b.created_at));
}

/// Every reply under `parent`, oldest first (`comments.list parentId=`).
pub fn all_replies<T: Transport>(
    s: &Session<'_, T>,
    parent: &str,
    video_id: &str,
    mine: &str,
) -> Result<Vec<Comment>, CliError> {
    let (items, _) = s.list(
        "comments",
        &[
            ("part", "snippet".into()),
            ("parentId", parent.to_string()),
            ("maxResults", "100".into()),
            ("textFormat", "plainText".into()),
        ],
        None,
    )?;
    let mut out = items
        .iter()
        .map(|c| comment(c, video_id, mine))
        .collect::<Result<Vec<_>, _>>()?;
    oldest_first(&mut out);
    Ok(out)
}

/// Comment threads, newest first: under one video (`video`), or across the
/// channel's videos (`channel`), published or held for review.
pub fn threads<T: Transport>(
    s: &Session<'_, T>,
    scope: ThreadScope<'_>,
    held: bool,
    limit: Option<usize>,
) -> Result<(Vec<Value>, bool), CliError> {
    let mut q: Vec<(&str, String)> = vec![
        ("part", "snippet,replies".into()),
        ("maxResults", "100".into()),
        ("textFormat", "plainText".into()),
        ("order", "time".into()),
    ];
    match scope {
        ThreadScope::Video(v) => q.push(("videoId", v.to_string())),
        ThreadScope::Channel(c) => q.push(("allThreadsRelatedToChannelId", c.to_string())),
    }
    if held {
        q.push(("moderationStatus", "heldForReview".into()));
    }
    s.list("commentThreads", &q, limit)
}

#[derive(Debug, Clone, Copy)]
pub enum ThreadScope<'a> {
    Video(&'a str),
    Channel(&'a str),
}

/// Each thread with every reply: the ones YouTube included, and when it
/// left some out, all of them read with `comments.list`. A thread whose
/// replies cannot be read keeps the included ones and is marked
/// `replies_cut`; the error is returned beside it.
pub fn complete_threads<T: Transport>(
    s: &Session<'_, T>,
    raw: &[Value],
    mine: &str,
) -> Result<Vec<(Comment, Option<CliError>)>, CliError> {
    let mut out = Vec::new();
    for t in raw {
        let (mut top, total) = thread(t, mine)?;
        let mut error = None;
        if total > top.replies.len() as u64 {
            match all_replies(s, &top.comment_id, &top.post_id, mine) {
                Ok(r) => top.replies = r,
                Err(e) if e.is_auth() || e.key_not_given() => return Err(e),
                Err(e) => {
                    top.replies_cut = true;
                    error = Some(e);
                }
            }
        }
        out.push((top, error));
    }
    Ok(out)
}

/// `comments.list id=` for one comment: the comment and its thread's
/// top-level id (itself, for a top-level comment).
pub fn comment_by_id<T: Transport>(s: &Session<'_, T>, id: &str) -> Result<Value, CliError> {
    let v = s.get(
        "comments",
        &[
            ("part", "snippet".into()),
            ("id", id.to_string()),
            ("textFormat", "plainText".into()),
        ],
    )?;
    v["items"]
        .as_array()
        .and_then(|i| i.first())
        .cloned()
        .ok_or_else(|| {
            CliError::NotFound(format!(
                "YouTube has no comment {id} that this channel can see"
            ))
        })
}

/// `commentThreads.list id=` for one thread.
pub fn thread_by_id<T: Transport>(s: &Session<'_, T>, id: &str) -> Result<Value, CliError> {
    let v = s.get(
        "commentThreads",
        &[
            ("part", "snippet,replies".into()),
            ("id", id.to_string()),
            ("textFormat", "plainText".into()),
        ],
    )?;
    v["items"]
        .as_array()
        .and_then(|i| i.first())
        .cloned()
        .ok_or_else(|| CliError::NotFound(format!("YouTube has no comment thread {id}")))
}

/// `comments.insert` of a reply under `parent`. 50 units. Never retried:
/// the caller reads back.
pub fn insert_reply<T: Transport>(
    s: &Session<'_, T>,
    parent: &str,
    text_original: &str,
) -> Result<Value, CliError> {
    s.write(
        "POST",
        "comments",
        &[("part", "snippet".into())],
        &json!({"snippet": {"parentId": parent, "textOriginal": text_original}}),
    )
}

/// `videoCategories.list` for a region, in the language given.
pub fn categories<T: Transport>(
    s: &Session<'_, T>,
    region: &str,
    language: &str,
) -> Result<Vec<Value>, CliError> {
    let v = s.get(
        "videoCategories",
        &[
            ("part", "snippet".into()),
            ("regionCode", region.to_string()),
            ("hl", language.to_string()),
        ],
    )?;
    Ok(v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            json!({
                "id": c["id"],
                "title": c["snippet"]["title"],
                "assignable": c["snippet"]["assignable"] == true,
            })
        })
        .collect())
}

/// A string field, when present and not empty.
pub fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// A count YouTube sends as a decimal string (`"1234"`); `None` when it is
/// absent (a count the owner hid).
pub fn count(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn missing(call: &str, field: &str) -> CliError {
    CliError::Upstream(format!("YouTube's {call} answer has no {field}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_as_seconds() {
        assert_eq!(iso_duration("PT15S"), Some(15));
        assert_eq!(iso_duration("PT1M5S"), Some(65));
        assert_eq!(iso_duration("PT2H"), Some(7200));
        assert_eq!(iso_duration("P1DT1S"), Some(86_401));
        assert_eq!(iso_duration("P0D"), Some(0));
        assert_eq!(iso_duration("PT1X"), None);
        assert_eq!(iso_duration("PT5"), None);
        assert_eq!(iso_duration("15S"), None);
    }

    #[test]
    fn a_short_is_vertical_or_square_and_three_minutes_or_less() {
        let frame =
            |w: u64, h: u64| json!({"videoStreams": [{"widthPixels": w, "heightPixels": h}]});
        assert_eq!(kind(Some(15), &frame(1080, 1920)), Some("short"));
        assert_eq!(kind(Some(15), &frame(1080, 1080)), Some("short"));
        assert_eq!(kind(Some(181), &frame(1080, 1920)), Some("video"));
        assert_eq!(kind(Some(15), &frame(1920, 1080)), Some("video"));
        let turned = json!({"videoStreams": [{"widthPixels": 1920, "heightPixels": 1080, "rotation": "clockwise"}]});
        assert_eq!(kind(Some(15), &turned), Some("short"));
        assert_eq!(kind(Some(15), &json!({})), None);
        assert_eq!(kind(None, &frame(1080, 1920)), None);
    }

    #[test]
    fn counts_are_strings_or_absent() {
        assert_eq!(count(&json!("1234")), Some(1234));
        assert_eq!(count(&json!(7)), Some(7));
        assert_eq!(count(&Value::Null), None);
        assert_eq!(count(&json!("n/a")), None);
    }
}
