//! A signed-in session's requests to the YouTube Data API: the access token
//! renewed under the family's lock, retries on Google's transient answers,
//! and YouTube's errors mapped onto the family's exit codes.

use std::cell::RefCell;
use std::time::Duration;

use pk_cli_auth::oauth::{ClientAuth, OAuthClient, TokenRequest, TokenSet};
use pk_cli_auth::profile::store_renewal;
use pk_cli_auth::refresh_lock::{RefreshLock, Renewing};
use pk_cli_config::ConfigStore;
use pk_cli_core::transport::{HttpRequest, HttpResponse, Transport};
use pk_cli_core::{block_on, CliError, Reason};
use pk_cli_secrets::Secret;
use serde_json::{json, Value};

use crate::commands::ProfileUse;
use crate::config::Config;
use crate::vault::{self, Vault};

pub const BIN: &str = "youtube";

/// The project's daily quota is spent; it resets at midnight Pacific time.
pub const QUOTA_EXCEEDED: Reason = Reason::Provider("quota_exceeded");
/// The channel's own daily upload limit, apart from the project's quota.
pub const UPLOAD_LIMIT: Reason = Reason::Provider("upload_limit_exceeded");
/// The sign-in lacks a scope the call needs.
pub const MISSING_SCOPE: Reason = Reason::Provider("missing_scope");
/// The sign-in acts as another channel than the one the run is for: the
/// config's record, or the one the profile had when the run started.
pub const ACCOUNT_MISMATCH: Reason = Reason::AccountMismatch;
/// The Google account has no YouTube channel.
pub const NO_CHANNEL: Reason = Reason::Provider("no_channel");
/// The video's comments are turned off (made-for-kids videos always are).
pub const COMMENTS_DISABLED: Reason = Reason::Provider("comments_disabled");

/// How many times one request is tried on a 429, a 5xx or a rate limit.
const ATTEMPTS: u32 = 4;

/// The longest a `Retry-After` is honoured before giving up.
const MAX_WAIT: Duration = Duration::from_secs(60);

/// Renews an expiring access token five minutes early.
const SKEW_SECS: u64 = 300;

/// A runaway pager stops here.
pub const MAX_PAGES: usize = 200;

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The OAuth client a session renews with. Google's Desktop clients send
/// their secret with every grant.
pub struct Client {
    pub id: String,
    pub secret: Secret,
    pub token_url: String,
}

impl Client {
    pub fn auth(&self) -> ClientAuth {
        ClientAuth::SecretPost {
            client_id: self.id.clone(),
            secret: Secret::new(self.secret.expose().to_string()),
        }
    }
}

/// The signed-in account, for a run of requests.
pub struct Session<'a, T: Transport> {
    pub transport: &'a T,
    pub vault: &'a dyn Vault,
    pub lock: &'a RefreshLock,
    /// A renewal looks in it whether the profile is still there.
    pub config: &'a ConfigStore,
    pub client: Client,
    pub api_base: String,
    pub upload_base: String,
    /// The profile the requests act as: a renewal reads and writes its
    /// sign-in's vault entry.
    pub profile: ProfileUse,
    tokens: RefCell<TokenSet>,
    /// The channel the run is for. A sign-in stored meanwhile, which a
    /// renewal picks up, has to act as it.
    pub channel: Option<String>,
    /// How a wait between tries is spent; the tests pass one that returns.
    pub sleep: fn(Duration),
}

impl<'a, T: Transport> Session<'a, T> {
    // Each is a separate piece the caller holds; a struct for them would
    // only rename this list.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        transport: &'a T,
        vault: &'a dyn Vault,
        lock: &'a RefreshLock,
        config: &'a ConfigStore,
        client: Client,
        api_base: String,
        upload_base: String,
        profile: ProfileUse,
        tokens: TokenSet,
    ) -> Self {
        Session {
            transport,
            vault,
            lock,
            config,
            client,
            api_base,
            upload_base,
            profile,
            tokens: RefCell::new(tokens),
            channel: None,
            sleep: std::thread::sleep,
        }
    }

    /// The current access token, renewed first when it is due.
    pub fn access_token(&self) -> Result<String, CliError> {
        let due = self.tokens.borrow().is_expired(now(), SKEW_SECS);
        if due {
            self.renew(None)?;
        }
        Ok(self.tokens.borrow().access_token.clone())
    }

    /// The tokens as they stand, for a caller that stores them elsewhere.
    pub fn tokens(&self) -> TokenSet {
        self.tokens.borrow().clone()
    }

    /// Renew under the family's lock. With `refused`, only when the stored
    /// token is still the one Google refused (another process may have
    /// renewed meanwhile); without, when the stored one is due.
    pub fn renew(&self, refused: Option<&str>) -> Result<(), CliError> {
        let fresh = self.lock.renew(
            // What is stored does not name its channel, and asking YouTube takes a
            // token that works: `check_channel` does it right after, before
            // anything else is sent.
            Renewing::For(&|_| Ok(true)),
            || {
                vault::load_tokens(self.vault, &self.profile.signin)?.ok_or_else(|| {
                    CliError::Auth("the sign-in was removed".into())
                        .because(Reason::NoCredential)
                        .with_remedy(format!("sign in again with `{}`", self.profile.login()))
                })
            },
            |latest| match refused {
                Some(token) => latest.access_token == token,
                None => latest.is_expired(now(), SKEW_SECS),
            },
            |latest| {
                let refresh = latest.refresh_token().ok_or_else(|| {
                    CliError::Auth("the stored sign-in has no refresh token".into())
                        .because(Reason::CredentialRefused)
                        .with_remedy(format!("sign in again with `{}`", self.profile.login()))
                })?;
                let oauth = OAuthClient::new(self.transport, BIN, env!("CARGO_PKG_VERSION"));
                let answer = block_on(oauth.token(
                    &self.client.token_url,
                    &self.client.auth(),
                    &TokenRequest::refresh(&refresh),
                ))
                .map_err(|e| {
                    if e.is_auth() {
                        CliError::Auth(format!(
                            "Google no longer accepts this sign-in ({}): it was revoked, unused \
                             for six months, or the OAuth consent screen is in Testing, where \
                             sign-ins last 7 days",
                            e.message()
                        ))
                        .because(Reason::CredentialRefused)
                        .with_remedy(format!("sign in again with `{}`", self.profile.login()))
                    } else {
                        e
                    }
                })?;
                let fresh = TokenSet::from_response(answer, now(), Some(&latest));
                store_renewal(
                    || Ok(self.config.load::<Config>()?.profiles),
                    &self.profile.stored,
                    |_| vault::save_tokens(self.vault, &self.profile.signin, &fresh),
                )?;
                Ok(fresh)
            },
        )?;
        // A renewal keeps the refresh token; another one is another sign-in.
        if self.tokens.borrow().refresh_token != fresh.refresh_token {
            self.check_channel(&fresh)?;
        }
        *self.tokens.borrow_mut() = fresh;
        Ok(())
    }

    /// Refuse a sign-in stored since the run started that is not for its
    /// channel. Asked of YouTube: the config's record is written a moment
    /// after the sign-in.
    fn check_channel(&self, fresh: &TokenSet) -> Result<(), CliError> {
        let Some(want) = &self.channel else {
            return Ok(());
        };
        let req = HttpRequest::get(self.url("channels"))
            .query(&[("part", "id".to_string()), ("mine", "true".to_string())])
            .header("Authorization", format!("Bearer {}", fresh.access_token))
            .header("Accept", "application/json")
            .user_agent(BIN, env!("CARGO_PKG_VERSION"));
        let resp = block_on(self.transport.send(req))?;
        if !resp.is_success() {
            return Err(youtube_error(&resp));
        }
        let got = parse(&resp)?["items"][0]["id"]
            .as_str()
            .unwrap_or("none")
            .to_string();
        if &got == want {
            return Ok(());
        }
        Err(CliError::Auth(format!(
            "this profile was signed in again as channel {got} while this command ran for channel \
             {want}; it stopped there"
        ))
        .because(ACCOUNT_MISMATCH)
        .with_remedy(format!(
            "`{}` as the channel's owner, then run the command again",
            self.profile.login()
        )))
    }

    /// `path` under the API base (`channels`, `videos?id=…`).
    pub fn url(&self, path: &str) -> String {
        format!("{}/{}", self.api_base, path.trim_start_matches('/'))
    }

    /// One request with the token, retried on Google's transient answers
    /// (429, 5xx, a 403 rate limit) and once more after a renewal on a 401.
    /// `retry` is false for a write that must not be made twice: a failure
    /// that may have landed is returned as it is.
    pub fn send(
        &self,
        retry: bool,
        build: impl Fn() -> HttpRequest,
    ) -> Result<HttpResponse, CliError> {
        self.send_checked(retry, build, || Ok(()))
    }

    fn send_checked(
        &self,
        retry: bool,
        build: impl Fn() -> HttpRequest,
        before_send: impl Fn() -> Result<(), CliError>,
    ) -> Result<HttpResponse, CliError> {
        // A write reaches these preparation steps only before its first
        // dispatch or after a definite 401 rejection. Keep the original
        // error and distinguish it from a lost response on the mutation.
        let before_dispatch = |e: CliError| {
            if !retry && e.exit_code() == 5 && e.reason().is_none() {
                e.because(Reason::Provider("write_not_applied"))
            } else {
                e
            }
        };
        let mut renewed = false;
        let mut attempt = 0;
        loop {
            attempt += 1;
            let token = self.access_token().map_err(before_dispatch)?;
            let req = build()
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/json")
                .user_agent(BIN, env!("CARGO_PKG_VERSION"));
            // A token read or renewal can outlive a time-sensitive request.
            // Check every attempt immediately before handing it to the transport.
            before_send().map_err(before_dispatch)?;
            let resp = match block_on(self.transport.send(req)) {
                Ok(r) => r,
                Err(_) if retry && attempt < ATTEMPTS => {
                    (self.sleep)(Duration::from_secs(1 << attempt));
                    continue;
                }
                Err(e) => return Err(e),
            };
            if resp.is_success() {
                return Ok(resp);
            }
            if resp.status == 401 && !renewed {
                renewed = true;
                self.renew(Some(&token)).map_err(before_dispatch)?;
                continue;
            }
            if retry && attempt < ATTEMPTS && transient(&resp) {
                let wait = resp
                    .retry_after(now() as i64)
                    .unwrap_or(Duration::from_secs(1 << attempt));
                if wait > MAX_WAIT {
                    return Err(youtube_error(&resp));
                }
                (self.sleep)(wait);
                continue;
            }
            return Err(youtube_error(&resp));
        }
    }

    /// One request with the token, renewed and sent once more on a 401, and
    /// otherwise returned whatever its status: the upload protocol answers
    /// 308 to a piece it kept, and a 5xx there is a reason to ask the
    /// session what it holds rather than to send the piece blindly again.
    pub fn exchange(&self, build: impl Fn() -> HttpRequest) -> Result<HttpResponse, CliError> {
        let mut renewed = false;
        loop {
            let token = self.access_token()?;
            let req = build()
                .header("Authorization", format!("Bearer {token}"))
                .user_agent(BIN, env!("CARGO_PKG_VERSION"));
            let resp = block_on(self.transport.send(req))?;
            if resp.status == 401 && !renewed {
                renewed = true;
                self.renew(Some(&token))?;
                continue;
            }
            return Ok(resp);
        }
    }

    pub fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, CliError> {
        let url = self.url(path);
        let resp = self.send(true, || HttpRequest::get(url.clone()).query(query))?;
        parse(&resp)
    }

    /// A JSON write. Not retried: a write that may have landed is not sent
    /// again; the caller reads back.
    pub fn write(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        body: &Value,
    ) -> Result<Value, CliError> {
        self.write_checked(method, path, query, body, || Ok(()))
    }

    pub(crate) fn write_checked(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, String)],
        body: &Value,
        before_send: impl Fn() -> Result<(), CliError>,
    ) -> Result<Value, CliError> {
        let url = self.url(path);
        let text = body.to_string();
        let resp = self.send_checked(
            false,
            || {
                HttpRequest::new(method, url.clone())
                    .query(query)
                    .header("Content-Type", "application/json")
                    .body(text.clone())
            },
            before_send,
        )?;
        parse(&resp)
    }

    /// Every item of a list method, across pages, up to `limit` when given.
    /// Whether more were left is the second value.
    pub fn list(
        &self,
        path: &str,
        query: &[(&str, String)],
        limit: Option<usize>,
    ) -> Result<(Vec<Value>, bool), CliError> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut q = query.to_vec();
            if let Some(t) = &token {
                q.push(("pageToken", t.clone()));
            }
            let page = self.get(path, &q)?;
            // An absent playlist or membership can authorize an insert. Never
            // mistake a malformed page for proof that the item is absent.
            if matches!(path, "playlists" | "playlistItems")
                && (!page["items"].is_array()
                    || page
                        .get("nextPageToken")
                        .is_some_and(|v| v.as_str().is_none_or(|t| t.trim().is_empty())))
            {
                return Err(CliError::Upstream(
                    "Incomplete playlist page. Check YouTube Studio".into(),
                ));
            }
            if let Some(items) = page["items"].as_array() {
                out.extend(items.iter().cloned());
            }
            let next = page["nextPageToken"].as_str().filter(|t| !t.is_empty());
            if let Some(max) = limit {
                if out.len() >= max {
                    let more = out.len() > max || next.is_some();
                    out.truncate(max);
                    return Ok((out, more));
                }
            }
            match next {
                Some(t) => token = Some(t.to_string()),
                None => return Ok((out, false)),
            }
        }
        Err(CliError::Upstream(format!(
            "YouTube kept paging {path} past {MAX_PAGES} pages"
        )))
    }
}

/// An answer worth trying again: 429, a 5xx, or a 403 whose reason is a
/// rate limit (not the daily quota, which waits for midnight Pacific).
fn transient(resp: &HttpResponse) -> bool {
    match resp.status {
        429 | 500 | 502 | 503 | 504 => true,
        403 => {
            let body: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
            matches!(
                error_reason(&body).as_deref(),
                Some("rateLimitExceeded" | "userRateLimitExceeded")
            )
        }
        _ => false,
    }
}

pub fn parse(resp: &HttpResponse) -> Result<Value, CliError> {
    if resp.body.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&resp.body).map_err(|_| {
        CliError::Upstream(format!(
            "YouTube answered HTTP {} with something other than JSON",
            resp.status
        ))
    })
}

pub fn login_remedy() -> String {
    format!("sign in again with `{BIN} --profile <NAME> auth login`")
}

/// YouTube's reason in an error body: `error.errors[0].reason` (the Data
/// API's own, such as `quotaExceeded`), else Google's `ErrorInfo.reason`.
pub fn error_reason(body: &Value) -> Option<String> {
    body["error"]["errors"]
        .as_array()
        .and_then(|e| e.iter().find_map(|d| d["reason"].as_str()))
        .or_else(|| {
            body["error"]["details"]
                .as_array()
                .and_then(|d| d.iter().find_map(|d| d["reason"].as_str()))
        })
        .map(str::to_string)
}

/// YouTube's error answer as the family's error. YouTube's message is
/// quoted, cut to printable text; it names the request, never the person.
pub fn youtube_error(resp: &HttpResponse) -> CliError {
    let body: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    let reason = error_reason(&body).unwrap_or_default();
    let message: String = body["error"]["message"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    let what = if reason.is_empty() {
        format!("HTTP {}", resp.status)
    } else {
        format!("HTTP {} {reason}", resp.status)
    };
    let text = if message.is_empty() {
        format!("YouTube: {what}")
    } else {
        format!("YouTube: {what}: {message}")
    };
    match (resp.status, reason.as_str()) {
        (_, "quotaExceeded" | "dailyLimitExceeded") => CliError::Upstream(text)
            .because(QUOTA_EXCEEDED)
            .with_remedy(
                "the project's daily quota resets at midnight Pacific time; `youtube quota` \
                 shows what each command costs",
            ),
        (_, "uploadLimitExceeded") => CliError::Upstream(text)
            .because(UPLOAD_LIMIT)
            .with_remedy("the channel's daily upload limit; try again tomorrow"),
        (_, "youtubeSignupRequired") => CliError::Auth(text).because(NO_CHANNEL).with_remedy(
            "create a YouTube channel for this Google account (youtube.com, Create a \
                 channel), then `youtube --profile <NAME> auth login` again",
        ),
        (
            _,
            "insufficientPermissions" | "ACCESS_TOKEN_SCOPE_INSUFFICIENT" | "insufficientScope",
        ) => CliError::Auth(text)
            .because(MISSING_SCOPE)
            .with_remedy(format!(
                "sign in again with `{BIN} --profile <NAME> auth login` and allow everything on \
                 Google's page"
            )),
        (_, "commentsDisabled") => CliError::Upstream(text).because(COMMENTS_DISABLED),
        (401, _) => CliError::Auth(text)
            .because(Reason::CredentialRefused)
            .with_remedy(login_remedy()),
        (403, _) => CliError::Auth(text).because(Reason::Forbidden),
        (429, _) => CliError::Upstream(text)
            .because(Reason::Provider("rate_limited"))
            .with_remedy("Wait for the rate limit to clear before trying again"),
        (404, _) => CliError::NotFound(text),
        (400, _) => CliError::Upstream(text).because(Reason::BadRequest),
        _ => CliError::Upstream(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn a_spent_quota_waits_for_midnight_pacific() {
        let e = youtube_error(&HttpResponse::new(403, fixture("error_quota.json")));
        assert_eq!(e.exit_code(), 5);
        assert_eq!(e.reason(), Some(QUOTA_EXCEEDED));
        assert!(e.remedy().unwrap().contains("midnight Pacific"));
        assert!(!transient(&HttpResponse::new(
            403,
            fixture("error_quota.json")
        )));
    }

    #[test]
    fn a_rate_limit_is_tried_again_and_comments_off_is_named() {
        assert!(transient(&HttpResponse::new(
            403,
            fixture("error_rate_limit.json")
        )));
        let e = youtube_error(&HttpResponse::new(
            403,
            fixture("error_comments_disabled.json"),
        ));
        assert_eq!(e.reason(), Some(COMMENTS_DISABLED));
        assert_eq!(e.exit_code(), 5);
    }

    #[test]
    fn other_statuses_keep_the_family_codes() {
        for (status, code) in [(404, 4), (429, 5), (500, 5), (400, 5), (401, 3), (403, 3)] {
            let e = youtube_error(&HttpResponse::new(status, "not json"));
            assert_eq!(e.exit_code(), code, "{status}");
        }
    }
}
