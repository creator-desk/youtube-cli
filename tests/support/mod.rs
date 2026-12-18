//! A stand-in for Google's OAuth and YouTube Data API endpoints, served from
//! the fixtures, and a context that uses it with an in-memory vault. No
//! socket, no Keychain.

#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pk_cli_auth::oauth::{TokenResponse, TokenSet};
use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_auth::vault::{KeyStore, MemoryKeys, ProfileRemoval, Vault as Sealed};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{ProfileName, StoredProfile};
use pk_cli_config::ConfigStore;
use pk_cli_core::transport::{HttpRequest, HttpResponse, Transport};
use pk_cli_core::{CliError, CommonArgs, Reason};
use pk_cli_secrets::Secret;
use serde_json::{json, Value};

use youtube::commands::{Ctx, ProfileUse};
use youtube::config::{Channel, Config};
use youtube::vault::{self, MemoryVault, Vault};

pub const BASE: &str = "http://127.0.0.1:9";
pub const CHANNEL: &str = "UCtestchannel00000000001";
pub const UPLOADS: &str = "UUtestchannel00000000001";
pub const CLIENT_ID: &str = "000-test.apps.googleusercontent.com";
/// The profile every test context acts as, and its vault entries. It is one
/// from before storage names, kept under its own name.
pub const TEST_PROFILE: &str = "work";
pub const SIGNIN: &str = "work/signin";
pub const UPLOADS_PREFIX: &str = "work/upload/";

pub fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

/// One resumable upload session.
#[derive(Debug, Default, Clone)]
pub struct Upload {
    pub metadata: Value,
    pub total: u64,
    pub bytes: Vec<u8>,
    pub video_id: Option<String>,
}

#[derive(Debug, Default)]
pub struct State {
    /// Every request: method, path, decoded query, and whether it carried
    /// the current access token.
    pub requests: Vec<(String, String, BTreeMap<String, String>, bool)>,
    pub sessions: BTreeMap<String, Upload>,
    /// The offset of every piece sent, in order.
    pub pieces: Vec<u64>,
    pub opened: usize,
    pub videos: Vec<Value>,
    pub collections: Vec<Value>,
    pub membership: Vec<Value>,
    pub lose_insert: bool,
    pub empty_insert: bool,
    pub reject_insert: bool,
    pub bad_page: Option<Value>,
    pub lose_thumbnail: bool,
    pub hidden_member_reads: usize,
    pub hidden_collection_reads: usize,
    pub stale_video_reads: usize,
    pub previous_video: Option<Value>,
    pub lose_video_response: bool,
    pub competing_title: bool,
    pub competing_description: bool,
    pub competing_tags: bool,
    pub comments: Vec<Value>,
    pub threads: Vec<Value>,
    pub inserted: Vec<Value>,
    pub token: String,
    pub token_grants: Vec<String>,
    pub revoked: Vec<String>,
    /// The next piece starting at this offset keeps half its bytes and the
    /// connection drops.
    pub drop_piece_at: Option<u64>,
    /// Every upload PUT fails to connect while set.
    pub unreachable: bool,
    /// Sessions YouTube has forgotten (404).
    pub expired: Vec<String>,
    /// The next API call answers 401, as for an access token Google ended.
    pub refuse_next: bool,
    /// A refresh answers invalid_grant.
    pub refresh_revoked: bool,
    pub quota_spent: bool,
    /// The channel as `channels.list` serves it.
    pub channel: Value,
    /// Its settings before the last update, served by the next
    /// `stale_channel_reads` reads.
    pub previous_channel: Option<Value>,
    pub stale_channel_reads: usize,
    /// Every `channels.update` body.
    pub channel_updates: Vec<Value>,
    /// `channels.update` keeps no keywords, as for ones YouTube cut.
    pub drop_keywords: bool,
    /// `channels.update` answers this status instead of the channel, after
    /// applying the change when the flag is set (a 503 that landed).
    pub update_fails: Option<(u16, bool)>,
    /// `channels.update` also sets this member, which the request did not
    /// carry.
    pub add_on_update: Option<(&'static str, Value)>,
}

pub struct FakeGoogle {
    pub state: RefCell<State>,
}

impl FakeGoogle {
    pub fn new() -> Self {
        let mut comments = Vec::new();
        let mut threads = Vec::new();
        for t in fixture("comment_threads.json")["items"].as_array().unwrap() {
            threads.push(t.clone());
            comments.push(t["snippet"]["topLevelComment"].clone());
        }
        for c in fixture("comment_replies.json")["items"].as_array().unwrap() {
            comments.push(c.clone());
        }
        for t in fixture("comment_threads.json")["items"].as_array().unwrap() {
            for r in t["replies"]["comments"].as_array().into_iter().flatten() {
                if !comments.iter().any(|c| c["id"] == r["id"]) {
                    comments.push(r.clone());
                }
            }
        }
        FakeGoogle {
            state: RefCell::new(State {
                videos: fixture("videos_list.json")["items"]
                    .as_array()
                    .unwrap()
                    .clone(),
                comments,
                threads,
                token: "ya29.test-access-token".into(),
                channel: fixture("channels_mine.json")["items"][0].clone(),
                ..State::default()
            }),
        }
    }

    pub fn count(&self, method: &str, path: &str) -> usize {
        self.state
            .borrow()
            .requests
            .iter()
            .filter(|(m, p, _, _)| m == method && p.ends_with(path))
            .count()
    }

    pub fn calls(&self) -> usize {
        self.state.borrow().requests.len()
    }

    pub fn answer(&self, req: &HttpRequest) -> Result<HttpResponse, CliError> {
        let (path, query) = split(&req.url);
        let bearer = req
            .header_value("authorization")
            .map(|h| h.trim_start_matches("Bearer ").to_string());
        let mut st = self.state.borrow_mut();
        let authed = bearer.as_deref() == Some(st.token.as_str());
        st.requests
            .push((req.method.clone(), path.clone(), query.clone(), authed));

        if path == "/token" {
            let form = decode_form(req.body.as_deref().unwrap_or_default());
            let grant = form.get("grant_type").cloned().unwrap_or_default();
            st.token_grants.push(grant.clone());
            if grant == "refresh_token" && st.refresh_revoked {
                return Ok(json_resp(400, fixture("error_invalid_grant.json")));
            }
            let body = if grant == "authorization_code" {
                fixture("token.json")
            } else {
                fixture("token_refresh.json")
            };
            st.token = body["access_token"].as_str().unwrap().into();
            return Ok(json_resp(200, body));
        }
        if path == "/revoke" {
            let form = decode_form(req.body.as_deref().unwrap_or_default());
            st.revoked
                .push(form.get("token").cloned().unwrap_or_default());
            return Ok(HttpResponse::new(200, "{}"));
        }

        if !authed || st.refuse_next {
            st.refuse_next = false;
            return Ok(json_resp(401, fixture("error_unauthorized.json")));
        }
        if st.quota_spent && path.starts_with("/youtube/v3/") {
            return Ok(json_resp(403, fixture("error_quota.json")));
        }

        if path == "/upload/youtube/v3/thumbnails/set" {
            assert_eq!(req.method, "POST");
            if st.lose_thumbnail {
                return Err(CliError::Upstream("lost reply".into()));
            }
            assert_eq!(query["uploadType"], "media");
            assert_eq!(query["videoId"], "vid00000002");
            assert_eq!(req.header_value("Content-Type"), Some("image/jpeg"));
            assert_eq!(req.bytes.as_deref().unwrap(), &[255, 216, 255, 1, 255, 217]);
            return Ok(json_resp(
                200,
                json!({"items":[{"default":{"url":"https://example.org/sample.jpg"}}]}),
            ));
        }

        // The upload protocol.
        if path == "/upload/youtube/v3/videos" && req.method == "POST" {
            assert_eq!(
                query.get("uploadType").map(String::as_str),
                Some("resumable")
            );
            let total: u64 = req
                .header_value("x-upload-content-length")
                .unwrap()
                .parse()
                .unwrap();
            st.opened += 1;
            let url = format!(
                "{BASE}/upload/youtube/v3/videos?uploadType=resumable&upload_id=testupload{}",
                st.opened
            );
            let metadata: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
            st.sessions.insert(
                url.clone(),
                Upload {
                    metadata,
                    total,
                    ..Upload::default()
                },
            );
            return Ok(HttpResponse::new(200, "").header("Location", url));
        }
        if path == "/upload/youtube/v3/videos" && req.method == "PUT" {
            if st.unreachable {
                return Err(CliError::Upstream(
                    "could not reach http://127.0.0.1:9".into(),
                ));
            }
            let url = req.url.clone();
            if st.expired.contains(&url) || !st.sessions.contains_key(&url) {
                return Ok(HttpResponse::new(404, "Not Found"));
            }
            let range = req.header_value("content-range").unwrap().to_string();
            let drop_at = st.drop_piece_at;
            let mut up = st.sessions.get(&url).unwrap().clone();
            if let Some(v) = &up.video_id {
                let video = st.videos.iter().find(|x| &x["id"] == v).unwrap().clone();
                return Ok(json_resp(200, video));
            }
            if let Some(rest) = range.strip_prefix("bytes */") {
                assert_eq!(rest.parse::<u64>().unwrap(), up.total);
            } else {
                let (span, _) = range
                    .strip_prefix("bytes ")
                    .unwrap()
                    .split_once('/')
                    .unwrap();
                let (from, to) = span.split_once('-').unwrap();
                let (from, to): (u64, u64) = (from.parse().unwrap(), to.parse().unwrap());
                st.pieces.push(from);
                let piece = req.bytes.as_ref().expect("a piece is a byte body");
                assert_eq!(piece.len() as u64, to - from + 1);
                if from == up.bytes.len() as u64 {
                    if drop_at == Some(from) {
                        st.drop_piece_at = None;
                        up.bytes.extend_from_slice(&piece[..piece.len() / 2]);
                        st.sessions.insert(url, up);
                        return Err(CliError::Upstream(
                            "the connection to http://127.0.0.1:9 was reset".into(),
                        ));
                    }
                    up.bytes.extend_from_slice(piece);
                }
            }
            if up.bytes.len() as u64 == up.total {
                let mut video = fixture("video_insert.json");
                let id = format!("vid0000000{}", 2 + st.opened);
                video["id"] = json!(id);
                video["snippet"]["title"] = up.metadata["snippet"]["title"].clone();
                video["snippet"]["description"] = up.metadata["snippet"]["description"].clone();
                video["status"]["privacyStatus"] = up.metadata["status"]["privacyStatus"].clone();
                if let Some(at) = up.metadata["status"].get("publishAt") {
                    video["status"]["publishAt"] = at.clone();
                }
                up.video_id = Some(id);
                st.videos.insert(0, video.clone());
                st.sessions.insert(url, up);
                return Ok(json_resp(201, video));
            }
            let held = up.bytes.len();
            st.sessions.insert(url, up);
            let resp = HttpResponse::new(308, "");
            return Ok(if held > 0 {
                resp.header("Range", format!("bytes=0-{}", held - 1))
            } else {
                resp
            });
        }

        let route = path.trim_start_matches("/youtube/v3/");
        match (req.method.as_str(), route) {
            ("GET", "channels") => {
                if st.competing_tags {
                    st.videos[0]["snippet"]["tags"] = json!(["newer"]);
                }
                if st.competing_title {
                    st.videos[0]["snippet"]["title"] = json!("Title edited elsewhere");
                }
                if st.competing_description {
                    st.videos[0]["snippet"]["description"] = json!("Changed elsewhere");
                }
                assert_eq!(query.get("mine").map(String::as_str), Some("true"));
                let item = match st.previous_channel.clone() {
                    Some(old) if st.stale_channel_reads > 0 => {
                        st.stale_channel_reads -= 1;
                        old
                    }
                    _ => st.channel.clone(),
                };
                let mut list = fixture("channels_mine.json");
                list["items"] = json!([item]);
                Ok(json_resp(200, list))
            }
            ("PUT", "channels") => {
                // channels.update: every writable member of
                // brandingSettings.channel is replaced by the request's, a
                // missing one cleared and a missing language set to `en`.
                assert_eq!(
                    query.get("part").map(String::as_str),
                    Some("brandingSettings")
                );
                let body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
                assert_eq!(body["id"], CHANNEL);
                st.channel_updates.push(body.clone());
                if let Some((status, false)) = st.update_fails {
                    return Ok(json_resp(status, json!({"error": {"code": status}})));
                }
                let sent = &body["brandingSettings"]["channel"];
                let mut ch = st.channel.clone();
                let mut b = sent.as_object().unwrap().clone();
                b.insert("title".into(), ch["snippet"]["title"].clone());
                if st.drop_keywords {
                    b.remove("keywords");
                }
                if let Some((key, v)) = &st.add_on_update {
                    b.insert((*key).into(), v.clone());
                }
                b.entry("defaultLanguage").or_insert(json!("en"));
                ch["brandingSettings"]["channel"] = Value::Object(b);
                ch["snippet"]["description"] =
                    sent.get("description").cloned().unwrap_or(json!(""));
                let old = std::mem::replace(&mut st.channel, ch.clone());
                st.previous_channel = Some(old);
                if let Some((status, true)) = st.update_fails {
                    return Ok(json_resp(status, json!({"error": {"code": status}})));
                }
                Ok(json_resp(200, ch))
            }
            ("GET", "playlists") => {
                assert_eq!(query["mine"], "true");
                if let Some(page) = &st.bad_page {
                    return Ok(json_resp(200, page.clone()));
                }
                if !query.contains_key("pageToken") {
                    return Ok(json_resp(200, json!({"items":[],"nextPageToken":"later"})));
                }
                assert_eq!(query["pageToken"], "later");
                if !st.collections.is_empty() && st.hidden_collection_reads > 0 {
                    st.hidden_collection_reads -= 1;
                    return Ok(json_resp(200, json!({"items":[]})));
                }
                Ok(json_resp(200, json!({"items":st.collections})))
            }
            ("GET", "playlistItems") if query["playlistId"] == "PLtest" => {
                if !query.contains_key("pageToken") {
                    return Ok(json_resp(200, json!({"items":[],"nextPageToken":"later"})));
                }
                if !st.membership.is_empty() && st.hidden_member_reads > 0 {
                    st.hidden_member_reads -= 1;
                    return Ok(json_resp(200, json!({"items":[]})));
                }
                Ok(json_resp(200, json!({"items":st.membership})))
            }
            ("POST", "playlists" | "playlistItems") => {
                if st.reject_insert {
                    return Ok(json_resp(429, json!({"error":{"message":"Please wait"}})));
                }
                let mut body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
                if route == "playlists" {
                    assert_eq!(query["part"], "snippet,status");
                    assert_eq!(body["status"]["privacyStatus"], "private");
                    body["id"] = json!("PLtest");
                    body["snippet"]["channelId"] = json!(CHANNEL);
                    st.collections.push(body.clone());
                } else {
                    assert_eq!(query["part"], "snippet");
                    assert_eq!(body["snippet"]["playlistId"], "PLtest");
                    assert_eq!(body["snippet"]["resourceId"]["kind"], "youtube#video");
                    body["id"] = json!("member");
                    st.membership.push(body.clone());
                }
                if st.empty_insert {
                    return Ok(json_resp(200, json!({})));
                }
                if st.lose_insert {
                    return Err(CliError::Upstream("response lost".into()));
                }
                Ok(json_resp(200, body))
            }
            ("GET", "playlistItems") => {
                assert_eq!(query.get("playlistId").map(String::as_str), Some(UPLOADS));
                Ok(json_resp(200, fixture("playlist_items.json")))
            }
            ("PUT", "videos") if query["part"] == "status" => {
                let body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
                assert_eq!(body["id"], st.videos[0]["id"]);
                assert!(body.get("snippet").is_none());
                assert_eq!(body["status"].as_object().unwrap().len(), 5);
                st.previous_video = Some(st.videos[0].clone());
                for key in [
                    "license",
                    "embeddable",
                    "publicStatsViewable",
                    "privacyStatus",
                    "publishAt",
                ] {
                    st.videos[0]["status"][key] = body["status"][key].clone();
                }
                if st.lose_video_response {
                    return Err(CliError::Upstream("response lost".into()));
                }
                Ok(json_resp(200, st.videos[0].clone()))
            }
            ("PUT", "videos") => {
                assert_eq!(query["part"], "snippet");
                let body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
                let index = st
                    .videos
                    .iter()
                    .position(|v| v["id"] == body["id"])
                    .unwrap();
                st.previous_video = Some(st.videos[index].clone());
                let mut snippet = body["snippet"].clone();
                if snippet["description"] == "" {
                    snippet.as_object_mut().unwrap().remove("description");
                }
                snippet["channelId"] = st.videos[index]["snippet"]["channelId"].clone();
                st.videos[index]["snippet"] = snippet;
                if st.lose_video_response {
                    return Err(CliError::Upstream("response lost".into()));
                }
                Ok(json_resp(200, st.videos[index].clone()))
            }
            ("GET", "videos") => {
                if let Some(old) = st
                    .previous_video
                    .clone()
                    .filter(|_| st.stale_video_reads > 0)
                {
                    st.stale_video_reads -= 1;
                    return Ok(json_resp(200, json!({"items":[old]})));
                }
                let ids: Vec<&str> = query
                    .get("id")
                    .map(|i| i.split(',').collect())
                    .unwrap_or_default();
                let items: Vec<Value> = st
                    .videos
                    .iter()
                    .filter(|v| ids.contains(&v["id"].as_str().unwrap()))
                    .cloned()
                    .collect();
                Ok(json_resp(
                    200,
                    json!({"kind": "youtube#videoListResponse", "items": items}),
                ))
            }
            ("GET", "commentThreads") => {
                if query.get("moderationStatus").map(String::as_str) == Some("heldForReview") {
                    return Ok(json_resp(200, fixture("comment_threads_held.json")));
                }
                let items: Vec<Value> = match query.get("id") {
                    Some(id) => st
                        .threads
                        .iter()
                        .filter(|t| t["id"] == *id.as_str())
                        .cloned()
                        .collect(),
                    None => st.threads.clone(),
                };
                Ok(json_resp(
                    200,
                    json!({"kind": "youtube#commentThreadListResponse", "items": items}),
                ))
            }
            ("GET", "comments") => {
                let items: Vec<Value> = if let Some(parent) = query.get("parentId") {
                    st.comments
                        .iter()
                        .filter(|c| c["snippet"]["parentId"] == *parent.as_str())
                        .cloned()
                        .collect()
                } else {
                    let id = query.get("id").unwrap();
                    st.comments
                        .iter()
                        .filter(|c| c["id"] == *id.as_str())
                        .cloned()
                        .collect()
                };
                Ok(json_resp(
                    200,
                    json!({"kind": "youtube#commentListResponse", "items": items}),
                ))
            }
            ("POST", "comments") => {
                let body: Value = serde_json::from_str(req.body.as_deref().unwrap()).unwrap();
                let parent = body["snippet"]["parentId"].as_str().unwrap().to_string();
                let text = body["snippet"]["textOriginal"].clone();
                let n = st.inserted.len() + 1;
                let mut c = fixture("comment_insert.json");
                c["id"] = json!(format!("{parent}.testinserted{n}"));
                c["snippet"]["parentId"] = json!(parent);
                c["snippet"]["textDisplay"] = text.clone();
                c["snippet"]["textOriginal"] = text;
                st.inserted.push(c.clone());
                st.comments.push(c.clone());
                // The thread's count and included replies are left as they
                // were: YouTube's lag a reply just sent.
                Ok(json_resp(200, c))
            }
            ("GET", "videoCategories") => Ok(json_resp(200, fixture("video_categories.json"))),
            _ => Ok(HttpResponse::new(404, "{}")),
        }
    }
}

impl Transport for FakeGoogle {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, CliError> {
        request.check_body()?;
        self.answer(&request)
    }
}

fn json_resp(status: u16, v: Value) -> HttpResponse {
    HttpResponse::new(status, v.to_string()).header("Content-Type", "application/json")
}

fn split(url: &str) -> (String, BTreeMap<String, String>) {
    let rest = url
        .strip_prefix(BASE)
        .unwrap_or_else(|| panic!("a request left the stand-in: {url}"));
    let (path, q) = rest.split_once('?').unwrap_or((rest, ""));
    (path.to_string(), decode_form(q))
}

fn decode_form(q: &str) -> BTreeMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k), decode(v))
        })
        .collect()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

static DIRS: AtomicUsize = AtomicUsize::new(0);

/// A directory of the test's own.
pub fn temp_dir() -> PathBuf {
    let n = DIRS.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("youtube-e2e-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A context over the stand-in: its own config file and lock, an
/// in-memory vault, waits that return at once, and 256 KiB pieces.
pub fn ctx(dir: &Path) -> (Ctx, Arc<MemoryVault>) {
    let vault = Arc::new(MemoryVault::default());
    let store = ConfigStore::new("youtube")
        .with_override(Some(dir.join("config.json")))
        .with_lock_dir(dir);
    let cfg = Config {
        client_id: Some(CLIENT_ID.into()),
        api_base: Some(format!("{BASE}/youtube/v3")),
        upload_base: Some(format!("{BASE}/upload/youtube/v3")),
        token_url: Some(format!("{BASE}/token")),
        authorize_url: Some(format!("{BASE}/auth")),
        revoke_url: Some(format!("{BASE}/revoke")),
        time_zone: Some("Asia/Tokyo".into()),
        ..Config::default()
    };
    let mut cfg = cfg;
    cfg.profiles
        .add_keyed_by_name(ProfileName::parse(TEST_PROFILE).unwrap());
    store.save(&cfg).unwrap();
    let profile = ProfileUse::of(&cfg.profiles, ProfileName::parse(TEST_PROFILE).unwrap()).unwrap();
    vault
        .write(vault::CLIENT_SECRET, &Secret::new("test-client-secret"))
        .unwrap();
    let ctx = Ctx {
        profile: Some(profile),
        common: CommonArgs {
            json: true,
            quiet: true,
            ..CommonArgs::default()
        },
        store,
        vault: vault.clone(),
        shared: None,
        lock: RefreshLock::at(dir.join("refresh.lock")),
        open: Box::new(|_: &str| false),
        sleep: |_| {},
        now: jiff::Timestamp::now,
        piece: 256 * 1024,
    };
    (ctx, vault)
}

/// The context of a channel already signed in.
pub fn signed_in(dir: &Path) -> (Ctx, Arc<MemoryVault>) {
    let (ctx, vault) = ctx(dir);
    let answer = TokenResponse::parse(&fixture("token.json").to_string()).unwrap();
    let tokens = TokenSet::from_response(answer, youtube::session::now(), None);
    vault::save_tokens(vault.as_ref(), SIGNIN, &tokens).unwrap();
    ctx.set_channel(Some(Channel {
        id: CHANNEL.into(),
        title: "Test Channel".into(),
        uploads: UPLOADS.into(),
        scopes: vec!["youtube.upload".into(), "youtube.force-ssl".into()],
    }))
    .unwrap();
    (ctx, vault)
}

/// A video file of `len` bytes that differ by position, so a misplaced
/// piece shows.
pub fn video_file(dir: &Path, name: &str, len: usize) -> PathBuf {
    let p = dir.join(name);
    let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    std::fs::write(&p, bytes).unwrap();
    p
}

/// The stand-in, with something another command does while a request is on
/// its way: `during` runs before each request is answered.
pub struct Meanwhile<F: Fn(&HttpRequest)> {
    pub google: FakeGoogle,
    pub during: F,
}

impl<F: Fn(&HttpRequest)> Transport for Meanwhile<F> {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, CliError> {
        (self.during)(&request);
        self.google.send(request).await
    }
}

/// A vault in which another command writes `entry` again right after this
/// one deletes it.
pub struct SignedInAgain {
    pub inner: Arc<MemoryVault>,
    pub entry: &'static str,
}

impl Vault for SignedInAgain {
    fn read(&self, name: &str) -> Result<Option<Secret>, CliError> {
        self.inner.read(name)
    }
    fn write(&self, name: &str, value: &Secret) -> Result<(), CliError> {
        self.inner.write(name, value)
    }
    fn delete(&self, name: &str) -> Result<bool, CliError> {
        let removed = self.inner.delete(name)?;
        if name == self.entry {
            self.inner.write(name, &Secret::new("signed in again"))?;
        }
        Ok(removed)
    }
    fn names(&self) -> Result<Vec<String>, CliError> {
        self.inner.names()
    }
    fn contains(&self, name: &str) -> Result<bool, CliError> {
        self.inner.contains(name)
    }
    fn count(&self) -> Result<usize, CliError> {
        self.inner.count()
    }
    fn clear_if_empty(&self) -> Result<bool, CliError> {
        self.inner.clear_if_empty()
    }
    fn place(&self) -> String {
        self.inner.place()
    }
    fn remove_owned(&self, gone: &StoredProfile) -> Result<ProfileRemoval, CliError> {
        self.inner.remove_owned(gone)
    }
    fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        self.inner.leftovers(args, found)
    }
    fn remove_leftover(&self, left: &Leftover) -> Result<ProfileRemoval, CliError> {
        self.inner.remove_leftover(left)
    }
}

/// What a [`Changing`] vault does once.
pub type Change = Box<dyn FnOnce(&MemoryVault) + Send>;

/// A vault another command changes right after this one's first read of
/// `entry`.
pub struct Changing {
    pub inner: Arc<MemoryVault>,
    pub entry: String,
    pub change: Mutex<Option<Change>>,
}

impl Vault for Changing {
    fn read(&self, name: &str) -> Result<Option<Secret>, CliError> {
        let found = self.inner.read(name);
        if name == self.entry {
            if let Some(change) = self.change.lock().unwrap().take() {
                change(&self.inner);
            }
        }
        found
    }
    fn write(&self, name: &str, value: &Secret) -> Result<(), CliError> {
        self.inner.write(name, value)
    }
    fn delete(&self, name: &str) -> Result<bool, CliError> {
        self.inner.delete(name)
    }
    fn names(&self) -> Result<Vec<String>, CliError> {
        self.inner.names()
    }
    fn contains(&self, name: &str) -> Result<bool, CliError> {
        self.inner.contains(name)
    }
    fn count(&self) -> Result<usize, CliError> {
        self.inner.count()
    }
    fn clear_if_empty(&self) -> Result<bool, CliError> {
        self.inner.clear_if_empty()
    }
    fn place(&self) -> String {
        self.inner.place()
    }
    fn remove_owned(&self, gone: &StoredProfile) -> Result<ProfileRemoval, CliError> {
        self.inner.remove_owned(gone)
    }
    fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        self.inner.leftovers(args, found)
    }
    fn remove_leftover(&self, left: &Leftover) -> Result<ProfileRemoval, CliError> {
        self.inner.remove_leftover(left)
    }
}

/// A Keychain that answers everything with its error.
pub struct Refusing(pub CliError);

impl KeyStore for Refusing {
    fn get(&self, _: &str) -> Result<Option<Secret>, CliError> {
        Err(self.0.clone())
    }
    fn set(&self, _: &str, _: &Secret) -> Result<(), CliError> {
        Err(self.0.clone())
    }
    fn delete(&self, _: &str) -> Result<bool, CliError> {
        Err(self.0.clone())
    }
}

/// How a Keychain does not give a key that is not lost: the dialog denied
/// (exit 1), refused or not answered (exit 3), and the Keychain not reached
/// (exit 5).
pub fn refusals() -> [CliError; 3] {
    [
        CliError::Keychain("denied".into()).because(Reason::KeyNotRead),
        CliError::Auth("not answered".into()).because(Reason::KeyNotRead),
        CliError::Upstream("not reached".into()).because(Reason::KeychainUnreachable),
    ]
}

/// The entries of `from` in a vault on disk whose Keychain gives its key, and
/// the same files behind `keys`.
pub fn sealed(
    dir: &Path,
    from: &MemoryVault,
    keys: impl KeyStore + 'static,
) -> (Sealed, Arc<Sealed>) {
    let dir = dir.join("vault");
    let given = Sealed::new(MemoryKeys::new(), dir.clone());
    for n in from.names().unwrap() {
        given.put(&n, &from.read(&n).unwrap().unwrap()).unwrap();
    }
    (given, Arc::new(Sealed::new(keys, dir)))
}

/// The test's config file, as another command opens it.
pub fn store(dir: &Path) -> ConfigStore {
    ConfigStore::new("youtube")
        .with_override(Some(dir.join("config.json")))
        .with_lock_dir(dir)
}
