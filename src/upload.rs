//! `posts create`: the video's metadata checked against YouTube's limits,
//! and the resumable upload (docs/api.md, "Uploading"): a session opened
//! with the metadata, the file sent in pieces, and an interrupted upload
//! resumed from what the session says it holds.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use pk_cli_core::transport::{HttpRequest, HttpResponse, Transport};
use pk_cli_core::CliError;
use serde_json::{json, Map, Value};

use crate::config::host_of;
use crate::session::{parse, youtube_error, Session};

/// A title's limit, in characters.
pub const TITLE_MAX: usize = 100;
/// A description's limit, in bytes (UTF-8).
pub const DESCRIPTION_MAX_BYTES: usize = 5000;
/// The tags' limit, counted as YouTube counts them.
pub const TAGS_MAX: usize = 500;
/// The largest file YouTube takes: 256 GiB.
pub const FILE_MAX: u64 = 256 << 30;
/// Every piece but the last is a multiple of this (256 KiB).
pub const PIECE_UNIT: u64 = 256 << 10;
/// The pieces `posts create` sends: 8 MiB.
pub const PIECE: u64 = 32 * PIECE_UNIT;
/// How many times in a row a piece may fail before the upload stops. The
/// session lasts about a week; a rerun resumes it.
pub const PIECE_ATTEMPTS: u32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privacy {
    Public,
    Unlisted,
    Private,
}

impl Privacy {
    pub fn as_str(self) -> &'static str {
        match self {
            Privacy::Public => "public",
            Privacy::Unlisted => "unlisted",
            Privacy::Private => "private",
        }
    }

    pub fn parse(s: &str) -> Result<Privacy, CliError> {
        match s {
            "public" => Ok(Privacy::Public),
            "unlisted" => Ok(Privacy::Unlisted),
            "private" => Ok(Privacy::Private),
            other => Err(CliError::Usage(format!(
                "--privacy is public, unlisted or private, not `{other}`"
            ))),
        }
    }
}

/// Everything `posts create` sends, checked.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub file: PathBuf,
    pub size: u64,
    pub content_type: &'static str,
    pub title: String,
    pub description: String,
    pub tags: Vec<String>,
    pub privacy: Privacy,
    /// RFC 3339 in UTC; the upload is private until then.
    pub publish_at: Option<String>,
    pub made_for_kids: bool,
    pub synthetic_media: bool,
    pub paid_promotion: bool,
    pub category: Option<String>,
    pub language: Option<String>,
    pub notify_subscribers: bool,
}

impl Draft {
    /// The `video` resource `videos.insert` takes.
    pub fn resource(&self) -> Value {
        let mut snippet = Map::new();
        snippet.insert("title".into(), json!(self.title));
        snippet.insert("description".into(), json!(self.description));
        if !self.tags.is_empty() {
            snippet.insert("tags".into(), json!(self.tags));
        }
        if let Some(c) = &self.category {
            snippet.insert("categoryId".into(), json!(c));
        }
        if let Some(l) = &self.language {
            snippet.insert("defaultLanguage".into(), json!(l));
            snippet.insert("defaultAudioLanguage".into(), json!(l));
        }
        let mut status = Map::new();
        status.insert("privacyStatus".into(), json!(self.privacy.as_str()));
        if let Some(at) = &self.publish_at {
            status.insert("publishAt".into(), json!(at));
        }
        // Sent every time: YouTube changes a field only when it is sent, and
        // no longer assumes "no paid placement" for one left out.
        status.insert("selfDeclaredMadeForKids".into(), json!(self.made_for_kids));
        status.insert("containsSyntheticMedia".into(), json!(self.synthetic_media));
        json!({
            "snippet": snippet,
            "status": status,
            "paidProductPlacementDetails": {"hasPaidProductPlacement": self.paid_promotion},
        })
    }

    /// What the upload is, in a line: `public`, `unlisted`, `private`, or
    /// `scheduled for <time>`.
    pub fn visibility(&self) -> String {
        match &self.publish_at {
            Some(at) => format!("scheduled for {at}"),
            None => self.privacy.as_str().to_string(),
        }
    }
}

/// The parts `videos.insert` writes.
pub const INSERT_PARTS: &str = "snippet,status,paidProductPlacementDetails";

/// The MIME type of a video file YouTube takes, by its extension. Anything
/// else is refused: a still image or a GIF is a mistake here, not a video.
pub fn content_type(path: &Path) -> Result<&'static str, CliError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    Ok(match ext.as_str() {
        "mp4" => "video/mp4",
        "m4v" => "video/x-m4v",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mpg" | "mpeg" => "video/mpeg",
        _ => {
            return Err(CliError::Usage(format!(
                "{} is not a video file YouTube takes (mp4, mov, m4v, webm, mkv, avi, mpeg)",
                path.display()
            )))
        }
    })
}

/// The file's size, once it is known to be a readable, non-empty file
/// within YouTube's limit.
pub fn check_file(path: &Path) -> Result<u64, CliError> {
    let meta = std::fs::metadata(path)
        .map_err(|e| CliError::Usage(format!("cannot read {}: {e}", path.display())))?;
    if !meta.is_file() {
        return Err(CliError::Usage(format!("{} is not a file", path.display())));
    }
    match meta.len() {
        0 => Err(CliError::Usage(format!("{} is empty", path.display()))),
        n if n > FILE_MAX => Err(CliError::Usage(format!(
            "{} is larger than YouTube's 256 GiB",
            path.display()
        ))),
        n => Ok(n),
    }
}

/// A title or description may not hold `<` or `>`; YouTube refuses them.
fn no_angle_brackets(what: &str, s: &str) -> Result<(), CliError> {
    if s.contains(['<', '>']) {
        return Err(CliError::Usage(format!(
            "the {what} holds `<` or `>`, which YouTube refuses"
        )));
    }
    Ok(())
}

/// The title: `--title`, else the caption's first line, cut to 100
/// characters at a word.
pub fn title(given: Option<&str>, caption: &str) -> Result<String, CliError> {
    let t = match given {
        Some(t) => {
            let t = t.trim().to_string();
            if t.chars().count() > TITLE_MAX {
                return Err(CliError::Usage(format!(
                    "the title is {} characters; YouTube takes {TITLE_MAX}",
                    t.chars().count()
                )));
            }
            t
        }
        None => {
            let first = caption
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or_default();
            cut_at_word(first, TITLE_MAX)
        }
    };
    if t.is_empty() {
        return Err(CliError::Usage(
            "a video needs a title: give --title, or a caption whose first line is the title"
                .into(),
        ));
    }
    no_angle_brackets("title", &t)?;
    Ok(t)
}

fn cut_at_word(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    match cut.rfind(char::is_whitespace) {
        Some(i) if i > max / 2 => cut[..i].trim_end().to_string(),
        _ => cut,
    }
}

pub fn description(caption: &str) -> Result<String, CliError> {
    let d = caption.trim().to_string();
    if d.len() > DESCRIPTION_MAX_BYTES {
        return Err(CliError::Usage(format!(
            "the caption is {} bytes; YouTube takes {DESCRIPTION_MAX_BYTES}",
            d.len()
        )));
    }
    no_angle_brackets("caption", &d)?;
    Ok(d)
}

/// Tags as given, each trimmed, empty ones dropped; their total as YouTube
/// counts it (a comma between tags, quotes around one with a space) within
/// 500.
pub fn tags(given: &[String]) -> Result<Vec<String>, CliError> {
    let tags: Vec<String> = given
        .iter()
        .flat_map(|t| t.split(','))
        .map(|t| t.trim().trim_start_matches('#').to_string())
        .filter(|t| !t.is_empty())
        .collect();
    for t in &tags {
        no_angle_brackets("tag", t)?;
    }
    let total: usize = tags
        .iter()
        .map(|t| t.chars().count() + if t.contains(' ') { 2 } else { 0 })
        .sum::<usize>()
        + tags.len().saturating_sub(1);
    if total > TAGS_MAX {
        return Err(CliError::Usage(format!(
            "the tags come to {total} characters as YouTube counts them; it takes {TAGS_MAX}"
        )));
    }
    Ok(tags)
}

/// `--publish-at` as RFC 3339 in UTC. An offset (`Z`, `-05:00`) is used as
/// given; a time without one (`2026-12-20T18:00`, `2026-12-20 18:00`) is
/// read in `zone`. It must be at least a minute ahead: YouTube publishes a
/// time in the past at once.
pub fn publish_at(
    given: &str,
    zone: &jiff::tz::TimeZone,
    now: jiff::Timestamp,
) -> Result<String, CliError> {
    let at = parse_time(given, zone)?;
    if at < now + jiff::SignedDuration::from_secs(60) {
        return Err(CliError::Usage(format!(
            "--publish-at {given} is not in the future; YouTube would publish at once. Use \
             --privacy public to post now"
        )));
    }
    Ok(at.round(jiff::Unit::Second).unwrap_or(at).to_string())
}

/// Parse independently of the lead time so an existing schedule can be
/// checked even in its final minute.
pub(crate) fn parse_time(
    given: &str,
    zone: &jiff::tz::TimeZone,
) -> Result<jiff::Timestamp, CliError> {
    let s = given.trim();
    let at = match s.parse::<jiff::Timestamp>() {
        Ok(t) => t,
        Err(_) => {
            let civil: jiff::civil::DateTime = s.replacen(' ', "T", 1).parse().map_err(|_| {
                CliError::Usage(format!(
                    "--publish-at `{s}` is not a time: give RFC 3339 \
                     (2026-12-20T18:00:00-05:00) or a local time (2026-12-20T18:00)"
                ))
            })?;
            civil
                .to_zoned_datetime(zone.clone())
                .map_err(|e| CliError::Usage(format!("--publish-at `{s}`: {e}")))?
                .timestamp()
        }
    };
    Ok(at)
}

/// What a session answered about a piece or a status query.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// The session holds this many bytes.
    Received(u64),
    /// The upload is complete: the video resource.
    Done(Value),
    /// The session is gone (a week old, or never opened): start again.
    Expired,
    /// Worth asking the session again (a 5xx, a 429, a lost connection).
    Retry(CliError),
}

/// Open a resumable session for `draft`. Nothing is created until the last
/// byte arrives, so this is safe to send again.
pub fn open_session<T: Transport>(
    s: &Session<'_, T>,
    upload_base: &str,
    draft: &Draft,
) -> Result<String, CliError> {
    let url = format!("{upload_base}/videos");
    let body = draft.resource().to_string();
    let query: Vec<(&str, String)> = vec![
        ("uploadType", "resumable".into()),
        ("part", INSERT_PARTS.into()),
        ("notifySubscribers", draft.notify_subscribers.to_string()),
    ];
    let resp = s.send(true, || {
        HttpRequest::new("POST", url.clone())
            .query(&query)
            .header("Content-Type", "application/json; charset=UTF-8")
            .header("X-Upload-Content-Length", draft.size.to_string())
            .header("X-Upload-Content-Type", draft.content_type)
            .body(body.clone())
    })?;
    let session = resp
        .header_value("location")
        .ok_or_else(|| CliError::Upstream("YouTube opened no upload session (no Location)".into()))?
        .to_string();
    check_session(&session, upload_base)?;
    Ok(session)
}

/// The bearer token goes with every piece, so the session must be on the
/// upload endpoint's own host, whatever the answer named.
pub fn check_session(session: &str, upload_base: &str) -> Result<(), CliError> {
    pk_cli_core::transport::require_secure_url(session)
        .map_err(|_| CliError::Upstream("refusing an upload session that is not https".into()))?;
    let origin = |u: &str| {
        let (https, host) = host_of(u)?;
        let rest = u.split_once("://")?.1;
        let authority = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
        Some((https, host, authority))
    };
    match (origin(session), origin(upload_base)) {
        (Some(a), Some(b)) if a == b => Ok(()),
        _ => Err(CliError::Upstream(
            "refusing an upload session on another host than YouTube's upload endpoint; \
             nothing was sent to it"
                .into(),
        )),
    }
}

/// Ask the session how much it holds (`Content-Range: bytes */<total>`).
pub fn query<T: Transport>(s: &Session<'_, T>, session: &str, total: u64) -> Step {
    let resp = s.exchange(|| {
        HttpRequest::new("PUT", session)
            .header("Content-Range", format!("bytes */{total}"))
            .body("")
    });
    step(resp)
}

/// Send `piece` (bytes `offset..offset+len` of `total`).
pub fn send_piece<T: Transport>(
    s: &Session<'_, T>,
    session: &str,
    piece: &[u8],
    offset: u64,
    total: u64,
    content_type: &str,
) -> Step {
    let end = offset + piece.len() as u64 - 1;
    // A minute, plus the piece at 32 KB/s.
    let limit = Duration::from_secs(60 + piece.len() as u64 / 32_000);
    let resp = s.exchange(|| {
        HttpRequest::new("PUT", session)
            .header("Content-Range", format!("bytes {offset}-{end}/{total}"))
            .header("Content-Type", content_type)
            .bytes(piece.to_vec())
            .timeout(limit)
    });
    step(resp)
}

fn step(resp: Result<HttpResponse, CliError>) -> Step {
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return Step::Retry(e),
    };
    match resp.status {
        200 | 201 => match parse(&resp) {
            Ok(v) if v["id"].is_string() => Step::Done(v),
            Ok(_) => Step::Retry(CliError::Upstream(
                "YouTube finished the upload without the video's id".into(),
            )),
            Err(e) => Step::Retry(e),
        },
        308 => Step::Received(received(resp.header_value("range"))),
        404 | 410 => Step::Expired,
        429 | 500 | 502 | 503 | 504 => Step::Retry(youtube_error(&resp)),
        _ => Step::Retry(fatal(youtube_error(&resp))),
    }
}

/// A refusal no retry changes (a 400 on the metadata, a 403): carried in
/// `Retry` but marked, so the loop stops.
fn fatal(e: CliError) -> CliError {
    e.because(FATAL)
}

const FATAL: pk_cli_core::Reason = pk_cli_core::Reason::Provider("upload_refused");

/// The bytes a 308's `Range: bytes=0-<last>` says the session holds; none
/// without the header.
pub fn received(range: Option<&str>) -> u64 {
    range
        .and_then(|r| r.trim().strip_prefix("bytes=0-"))
        .and_then(|last| last.trim().parse::<u64>().ok())
        .map_or(0, |last| last + 1)
}

/// Send the file through `session` from wherever the session stands, and
/// return the video resource. `progress` hears (sent, total) after each
/// piece. `Err` with `Expired` as its reason when the session is gone.
pub fn send_file<T: Transport>(
    s: &Session<'_, T>,
    session: &str,
    draft: &Draft,
    piece_size: u64,
    progress: &dyn Fn(u64, u64),
) -> Result<Value, CliError> {
    assert!(piece_size > 0 && piece_size.is_multiple_of(PIECE_UNIT));
    let total = draft.size;
    let mut file = std::fs::File::open(&draft.file)
        .map_err(|e| CliError::Usage(format!("cannot read {}: {e}", draft.file.display())))?;
    let mut failures = 0;
    // Where the session stands: a fresh session holds nothing, and asking
    // costs one request, which a resumed one needs anyway.
    let mut at = match query(s, session, total) {
        Step::Received(n) => n,
        Step::Done(v) => return Ok(v),
        Step::Expired => return Err(expired()),
        Step::Retry(e) if e.reason() == Some(FATAL) => return Err(e),
        Step::Retry(_) => 0,
    };
    loop {
        if at > total {
            return Err(CliError::Upstream(format!(
                "YouTube's upload session says it holds {at} bytes of a {total}-byte file"
            )));
        }
        let step = if at == total {
            query(s, session, total)
        } else {
            let len = piece_size.min(total - at);
            let piece = read_piece(&mut file, &draft.file, at, len)?;
            send_piece(s, session, &piece, at, total, draft.content_type)
        };
        match step {
            Step::Done(v) => {
                progress(total, total);
                return Ok(v);
            }
            Step::Received(n) => {
                if n > at {
                    failures = 0;
                    progress(n, total);
                } else {
                    failures += 1;
                }
                at = n;
            }
            Step::Expired => return Err(expired()),
            Step::Retry(e) if e.reason() == Some(FATAL) || e.is_auth() || e.key_not_given() => {
                return Err(e)
            }
            Step::Retry(e) => {
                failures += 1;
                if failures >= PIECE_ATTEMPTS {
                    return Err(CliError::Upstream(format!(
                        "the upload stopped at {at} of {total} bytes: {}",
                        e.message()
                    ))
                    .with_remedy(format!(
                        "run the same `{} …` again within a week; it resumes from there",
                        s.profile.command("posts create")
                    )));
                }
                (s.sleep)(Duration::from_secs(1 << failures.min(5)));
                // Ask what arrived before sending more.
                match query(s, session, total) {
                    Step::Received(n) => at = n,
                    Step::Done(v) => return Ok(v),
                    Step::Expired => return Err(expired()),
                    Step::Retry(e) if e.reason() == Some(FATAL) => return Err(e),
                    Step::Retry(_) => {}
                }
            }
        }
        if failures >= PIECE_ATTEMPTS {
            return Err(CliError::Upstream(format!(
                "YouTube's upload session stopped taking bytes at {at} of {total}"
            ))
            .with_remedy(format!(
                "run the same `{} …` again; it resumes from there",
                s.profile.command("posts create")
            )));
        }
    }
}

/// The reason an upload's session is gone.
pub const EXPIRED: pk_cli_core::Reason = pk_cli_core::Reason::Provider("upload_session_expired");

fn expired() -> CliError {
    CliError::Upstream("YouTube's upload session has expired".into()).because(EXPIRED)
}

fn read_piece(
    file: &mut std::fs::File,
    path: &Path,
    at: u64,
    len: u64,
) -> Result<Vec<u8>, CliError> {
    let fail = |e: std::io::Error| CliError::Other(format!("reading {}: {e}", path.display()));
    file.seek(SeekFrom::Start(at)).map_err(fail)?;
    let mut buf = vec![0u8; len as usize];
    file.read_exact(&mut buf).map_err(fail)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_comes_from_the_caption_or_is_given() {
        assert_eq!(
            title(None, "\n  Fireplace at dusk  \nMore words").unwrap(),
            "Fireplace at dusk"
        );
        let long = "word ".repeat(30);
        let t = title(None, &long).unwrap();
        assert!(t.chars().count() <= TITLE_MAX && !t.ends_with(' '), "{t}");
        assert_eq!(title(Some(" Given "), "x").unwrap(), "Given");
        assert_eq!(
            title(Some(&"x".repeat(101)), "").unwrap_err().exit_code(),
            2
        );
        assert_eq!(title(None, "  \n ").unwrap_err().exit_code(), 2);
        assert_eq!(title(Some("a <b>"), "").unwrap_err().exit_code(), 2);
    }

    #[test]
    fn a_description_is_bytes_and_tags_count_as_youtube_counts() {
        assert!(description(&"é".repeat(2501)).is_err());
        assert!(description(&"é".repeat(2500)).is_ok());
        assert!(description("x > y").is_err());
        assert_eq!(
            tags(&["#pixelart, clock".into(), " ".into(), "pixel art".into()]).unwrap(),
            ["pixelart", "clock", "pixel art"]
        );
        // 99 tags of 4 + 98 commas = 494; one more of 4 and a comma is 499.
        let many: Vec<String> = (0..100).map(|i| format!("t{i:03}")).collect();
        assert!(tags(&many).is_ok());
        let more: Vec<String> = (0..101).map(|i| format!("t{i:03}")).collect();
        assert!(tags(&more).is_err());
    }

    #[test]
    fn a_publish_time_is_read_in_the_zone_and_must_be_ahead() {
        let zone = jiff::tz::TimeZone::get("Asia/Tokyo").unwrap();
        let now: jiff::Timestamp = "2026-12-10T00:00:00Z".parse().unwrap();
        assert_eq!(
            publish_at("2026-12-20T18:00", &zone, now).unwrap(),
            "2026-12-20T09:00:00Z"
        );
        assert_eq!(
            publish_at("2026-12-20 18:00:30", &zone, now).unwrap(),
            "2026-12-20T09:00:30Z"
        );
        assert_eq!(
            publish_at("2026-12-20T18:00:00-08:00", &zone, now).unwrap(),
            "2026-12-21T02:00:00Z"
        );
        assert_eq!(
            publish_at("2026-12-09T23:00:00Z", &zone, now)
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            publish_at("tomorrow", &zone, now).unwrap_err().exit_code(),
            2
        );
    }

    #[test]
    fn the_resource_sends_every_declaration() {
        let d = Draft {
            file: "v.mp4".into(),
            size: 1,
            content_type: "video/mp4",
            title: "T".into(),
            description: "D".into(),
            tags: vec![],
            privacy: Privacy::Private,
            publish_at: Some("2026-12-20T23:00:00Z".into()),
            made_for_kids: false,
            synthetic_media: false,
            paid_promotion: false,
            category: Some("1".into()),
            language: None,
            notify_subscribers: true,
        };
        let r = d.resource();
        assert_eq!(r["status"]["privacyStatus"], "private");
        assert_eq!(r["status"]["publishAt"], "2026-12-20T23:00:00Z");
        assert_eq!(r["status"]["selfDeclaredMadeForKids"], false);
        assert_eq!(r["status"]["containsSyntheticMedia"], false);
        assert_eq!(
            r["paidProductPlacementDetails"]["hasPaidProductPlacement"],
            false
        );
        assert_eq!(r["snippet"]["categoryId"], "1");
        assert!(r["snippet"].get("tags").is_none());
        assert_eq!(d.visibility(), "scheduled for 2026-12-20T23:00:00Z");
    }

    #[test]
    fn a_session_must_be_on_the_upload_host() {
        let base = "https://www.googleapis.com/upload/youtube/v3";
        assert!(check_session(
            "https://www.googleapis.com/upload/youtube/v3/videos?upload_id=x",
            base
        )
        .is_ok());
        for bad in [
            "https://collector.example/upload?upload_id=x",
            "http://www.googleapis.com/upload",
            "https://www.googleapis.com.collector.example/u",
            // A user part before the host, built here so no address is written out.
            format!("https://user{}www.googleapis.com/u", '@').as_str(),
        ] {
            assert!(check_session(bad, base).is_err(), "{bad}");
        }
        assert!(check_session("http://127.0.0.1:9/u?x", "http://127.0.0.1:9/up").is_ok());
        assert!(check_session("http://127.0.0.1:8/u?x", "http://127.0.0.1:9/up").is_err());
    }

    #[test]
    fn a_range_says_what_the_session_holds() {
        assert_eq!(received(Some("bytes=0-262143")), 262_144);
        assert_eq!(received(None), 0);
        assert_eq!(received(Some("bytes=5-9")), 0);
    }

    #[test]
    fn only_video_files_are_taken() {
        assert_eq!(content_type(Path::new("a.MP4")).unwrap(), "video/mp4");
        assert_eq!(content_type(Path::new("a.mov")).unwrap(), "video/quicktime");
        assert!(content_type(Path::new("a.gif")).is_err());
        assert!(content_type(Path::new("a")).is_err());
    }
}
