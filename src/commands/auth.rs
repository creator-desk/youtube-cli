//! `youtube auth login|status|logout|set-client|key`.

use std::io::Read;
use std::time::Duration;

use pk_cli_auth::oauth::{AuthorizationCodeFlow, OAuthClient, TokenSet};
use pk_cli_auth::profile::store_signin;
use pk_cli_auth::vault::KEY_UNUSABLE;
use pk_cli_config::profile::ProfileName;
use pk_cli_core::transport::{percent_encode, HttpRequest, Transport};
use pk_cli_core::{block_on, output, CliError, Reason};
use pk_cli_secrets::Secret;
use serde_json::{json, Value};

use super::{transport, Ctx, ProfileUse, BIN};
use crate::cli::{AuthCmd, LoginArgs, LogoutArgs, SetClientArgs, StatusArgs};
use crate::config::{Channel, Config};
use crate::google;
use crate::session::{now, Session};
use crate::vault;
use crate::youtube;

pub fn run(ctx: &Ctx, cmd: &AuthCmd) -> Result<(), CliError> {
    match cmd {
        AuthCmd::Login(a) => login(ctx, a),
        AuthCmd::Status(a) => status(ctx, a),
        AuthCmd::Logout(a) => logout(ctx, a),
        AuthCmd::SetClient(a) => set_client(ctx, a),
        AuthCmd::Key(a) => {
            let Some(v) = &ctx.shared else {
                return Err(CliError::Other("no Keychain vault in this context".into()));
            };
            let code = v.check_key(a)?.emit(ctx.json());
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

fn login(ctx: &Ctx, a: &LoginArgs) -> Result<(), CliError> {
    login_with(ctx, a, &transport()?)
}

/// The sign-in over `t`, so the tests run it against a local stand-in.
pub fn login_with<T: Transport>(ctx: &Ctx, a: &LoginArgs, t: &T) -> Result<(), CliError> {
    let prof = ctx.profile()?;
    if a.timeout == 0 {
        return Err(CliError::Usage(
            "--timeout must be at least 1 minute".into(),
        ));
    }
    if let Some(h) = &a.login_hint {
        if !h.contains('@') || h.chars().any(char::is_whitespace) {
            return Err(CliError::Usage(
                "--login-hint takes an email address".into(),
            ));
        }
    }
    let cfg = ctx.config()?;
    ctx.client_id(&cfg)?;
    ctx.lock.before_signin()?;
    let client = ctx.client(&cfg)?;
    let mut flow = AuthorizationCodeFlow::new(BIN, cfg.authorize_url(), client.id.clone())
        .scope(google::scope_string())
        // A refresh token, and Google's page shown even to an account that
        // granted before, so every scope is asked for again.
        .param("access_type", "offline")
        .param("prompt", "consent");
    if let Some(h) = &a.login_hint {
        flow = flow.param("login_hint", h.clone());
    }
    let pending = flow.start()?;
    let opened = !a.no_browser && (ctx.open)(pending.url());
    if opened {
        ctx.note(format!(
            "Sign in to Google in the browser as the account that owns the channel, and allow \
             youtube. Waiting up to {} minutes.",
            a.timeout
        ));
    }
    // Printed either way, for a browser that did not open. The address
    // carries no secret: PKCE keeps the code useless to anyone else.
    eprintln!("Sign-in address:\n{}", pending.url());
    let code = pending.wait_for_code_with(Duration::from_secs(a.timeout * 60), |reason| {
        eprintln!("{reason}. Still waiting; press Ctrl-C to start again.")
    })?;
    let oauth = OAuthClient::new(t, BIN, env!("CARGO_PKG_VERSION"));
    let answer = block_on(oauth.token(
        &client.token_url,
        &client.auth(),
        &pending.token_request(&code),
    ))?;
    let tokens = TokenSet::from_response(answer, now(), None);
    if tokens.refresh_token.is_none() {
        return Err(CliError::Upstream(
            "Google gave no refresh token, so the sign-in would last an hour".into(),
        )
        .with_remedy(format!(
            "remove youtube's access at {} and run `{}` again",
            google::PERMISSIONS_URL,
            prof.login()
        )));
    }
    let granted: Vec<String> = google::granted(tokens.scope.as_deref().unwrap_or_default())
        .into_iter()
        .map(str::to_string)
        .collect();
    let missing: Vec<&str> = google::SCOPES
        .iter()
        .map(|s| s.name)
        .filter(|n| !granted.iter().any(|g| g == n))
        .collect();
    if !missing.is_empty() {
        return Err(CliError::Auth(format!(
            "Google's page did not grant {}; youtube needs every scope it asks for",
            missing.join(" and ")
        ))
        .because(Reason::Forbidden)
        .with_remedy(format!(
            "run `{}` again and tick every box on Google's page",
            prof.login()
        )));
    }
    // The channel the grant acts as. The session's renewal reads the vault,
    // but a token this fresh is not renewed.
    let channel = {
        let mut s = Session::new(
            t,
            ctx.vault.as_ref(),
            &ctx.lock,
            &ctx.store,
            ctx.client(&cfg)?,
            cfg.api_base().to_string(),
            cfg.upload_base().to_string(),
            prof.clone(),
            tokens.clone(),
        );
        s.sleep = ctx.sleep;
        youtube::my_channel(&s)?
    };
    // What this sign-in replaces, and what it stored, for putting it back if
    // the config then refuses the channel. An earlier sign-in that does not
    // read is none: replacing it is the remedy its error names.
    let (previous, stored) = store_signin(
        &ctx.lock,
        || Ok(ctx.config()?.profiles),
        &prof.stored,
        |_| {
            let previous = match ctx.vault.read(&prof.signin) {
                Err(e) if e.key_not_given() => return Err(e),
                previous => previous.ok().flatten(),
            };
            vault::save_tokens(ctx.vault.as_ref(), &prof.signin, &tokens)?;
            Ok((previous, ctx.vault.read(&prof.signin)?))
        },
    )?;
    let recorded = ctx.update_profile(|now, prof| {
        if now.client_id != cfg.client_id {
            return Err(CliError::Other(
                "the OAuth client was changed during the sign-in, which only the earlier \
                 client can renew"
                    .into(),
            )
            .with_remedy(format!("run `{}` again", prof.login())));
        }
        let before = now.channel_of(&prof.name)?;
        now.set_channel_of(
            &prof.name,
            Some(Channel {
                id: channel.id.clone(),
                title: channel.title.clone(),
                uploads: channel.uploads.clone(),
                scopes: granted.clone(),
            }),
        )?;
        Ok((before, prof.name.clone()))
    });
    let (before, name) = match recorded {
        Ok(recorded) => recorded,
        Err(e) => {
            if let Err(left) = undo_signin(ctx, prof, previous.as_ref(), stored.as_ref()) {
                eprintln!(
                    "warning: the new sign-in could not be taken back out of the vault ({left}); \
                     `{}` before using this profile",
                    prof.login()
                );
            }
            return Err(e);
        }
    };
    if let Some(old) = before.filter(|b| b.id != channel.id) {
        ctx.note(format!(
            "note: profile `{}` was signed in as channel {} before; it now acts as {}",
            name, old.id, channel.id
        ));
    }
    output::emit(
        ctx.json(),
        "auth-login",
        json!({
            "profile": name.as_str(),
            "stored": true,
            "verified": true,
            "channel_id": channel.id,
            "channel": channel.title,
            "url": channel.url,
            "scopes": granted,
            "expires_at": tokens.expires_at_rfc3339(),
        }),
        |v| {
            println!(
                "Signed in as channel {} ({}).",
                v["channel"].as_str().unwrap_or("-"),
                v["channel_id"].as_str().unwrap_or("-")
            )
        },
    );
    Ok(())
}

/// Take back a sign-in the config refused to record, so no profile acts as
/// one channel while its record names another: the sign-in it replaced is put
/// back, or, with none, or its profile removed, the entry is removed. Only
/// one that still holds what this run `stored` is touched: a sign-in finished
/// since is not undone.
fn undo_signin(
    ctx: &Ctx,
    prof: &ProfileUse,
    previous: Option<&Secret>,
    stored: Option<&Secret>,
) -> Result<(), CliError> {
    let Some(stored) = stored else {
        return Ok(());
    };
    ctx.lock.hold(|| {
        let now = ctx.vault.read(&prof.signin).ok().flatten();
        if now.as_ref().map(Secret::expose) != Some(stored.expose()) {
            return Ok(());
        }
        let kept = ctx.config()?.profiles.holder(&prof.stored).is_ok();
        match previous.filter(|_| kept) {
            Some(p) => ctx.vault.write(&prof.signin, p),
            None => ctx.vault.delete(&prof.signin).map(|_| ()),
        }
    })
}

fn status(ctx: &Ctx, a: &StatusArgs) -> Result<(), CliError> {
    status_with(ctx, a, &transport()?)
}

pub fn status_with<T: Transport>(ctx: &Ctx, a: &StatusArgs, t: &T) -> Result<(), CliError> {
    let cfg = ctx.config()?;
    let profile = ctx.unchanged(&cfg)?;
    let channel = cfg.channel_of(&profile.name)?;
    // The text line names the channel from its record; the document's
    // `account` member carries the same id for auth-status/v1.
    let channel_id = channel.as_ref().map(|c| c.id.clone());
    let mut v = json!({
        "required": true,
        "method": "browser-session",
        "profile": profile.name.as_str(),
        "authenticated": channel.is_some(),
        "account": channel.as_ref().map(|c| c.id.clone()),
        "username": channel.as_ref().map(|c| c.title.clone()),
        "scopes": channel.as_ref().map(|c| c.scopes.clone()).unwrap_or_default(),
        "client_configured": cfg.client_id.is_some(),
    });
    let mut code = 0;
    if a.check {
        match check(ctx, t) {
            Ok(expires) => {
                v["session_valid"] = true.into();
                v["credential_in_keychain"] = true.into();
                v["verified"] = true.into();
                if let Some(e) = expires {
                    v["expires_at"] = e.into();
                }
            }
            // Not checked: the Keychain did not give the key, or YouTube was not
            // reached. The sign-in may be fine, and a new one mends neither.
            Err(e) if e.key_not_given() || matches!(e.base(), CliError::Upstream(_)) => {
                return Err(e)
            }
            Err(e) => {
                v["session_valid"] = false.into();
                v["authenticated"] = false.into();
                v["error"] = e.to_json()["error"].clone();
                code = e.exit_code();
            }
        }
    }
    // The check asks Google, so a rename may have landed since.
    if let Some(name) = profile.called() {
        v["profile"] = name.as_str().into();
    }
    strip_nulls(&mut v);
    let login = profile.login();
    output::emit(ctx.json(), "auth-status", v, |v| {
        let who = v["username"].as_str().unwrap_or("-");
        let profile = v["profile"].as_str().unwrap_or("-");
        if v["authenticated"] == true {
            println!(
                "Profile {profile}: signed in as channel {who} ({})",
                channel_id.as_deref().unwrap_or("-")
            );
        } else if let Some(m) = v["error"]["message"].as_str() {
            println!("Profile {profile}: not usable: {m}");
        } else {
            println!("Profile {profile}: not signed in (`{login}`)");
        }
        if v["client_configured"] != true {
            println!("No OAuth client is configured (README, Owner steps).");
        }
    });
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// Renew if due and read the channel: proof the sign-in works.
fn check<T: Transport>(ctx: &Ctx, t: &T) -> Result<Option<String>, CliError> {
    let want = ctx.channel()?;
    let s = ctx.session(t)?;
    let got = youtube::my_channel(&s)?;
    ctx.check_channel(&got.id, &want.id)?;
    Ok(s.tokens().expires_at_rfc3339())
}

fn logout(ctx: &Ctx, a: &LogoutArgs) -> Result<(), CliError> {
    logout_with(ctx, a, &transport()?)
}

pub fn logout_with<T: Transport>(ctx: &Ctx, a: &LogoutArgs, t: &T) -> Result<(), CliError> {
    let v = logout_doc(ctx, a, t)?;
    let said = |k: &str| v[k].as_str().map(str::to_string);
    let (client_kept, revoke_error) = (said("client_kept"), said("revoke_error"));
    output::emit(ctx.json(), "auth-logout", v, |v| {
        println!(
            "{}{}{}{}",
            if v["removed"] == true {
                "Signed out"
            } else {
                "No sign-in was stored"
            },
            if v["revoked"] == true {
                ", and the grant is revoked at Google"
            } else {
                ""
            },
            if v["client_removed"] == true {
                "; the OAuth client is removed"
            } else {
                ""
            },
            if v["vault_key_removed"] == true {
                "; the vault is empty, and its Keychain key is removed"
            } else {
                ""
            }
        );
    });
    if let Some(why) = client_kept {
        ctx.note(format!("note: the OAuth client is kept: {why}"));
    }
    if let Some(e) = revoke_error {
        eprintln!(
            "warning: revoking at Google failed ({e}); remove youtube's access at {}",
            google::PERMISSIONS_URL
        );
    }
    Ok(())
}

/// Sign out, and the `auth-logout` document that says what went.
pub fn logout_doc<T: Transport>(ctx: &Ctx, a: &LogoutArgs, t: &T) -> Result<Value, CliError> {
    let prof = ctx.profile()?;
    let cfg = ctx.config()?;
    let revokes = !a.keep_grant && ctx.vault.contains(&prof.signin)?;
    let mut revoke_error = None;
    if revokes || a.forget {
        // The key is read first and by itself, so no Keychain dialog waits
        // under the locks below, and a key that was not given (denied, not
        // answered, not reached) stops this with nothing changed. A lost one
        // can never revoke the grant, and must not keep the sign-in here.
        match ctx.vault.names() {
            Ok(_) => {}
            Err(e) if e.reason() == Some(KEY_UNUSABLE) => revoke_error = revokes.then_some(e),
            Err(e) => return Err(e),
        }
    }
    let readable = revokes && revoke_error.is_none();
    let read = || match readable {
        true => vault::load_tokens(ctx.vault.as_ref(), &prof.signin).transpose(),
        false => None,
    };
    // Each grant once: a renewal keeps the refresh token, and Google knows a
    // revoked one no more.
    let mut tried: Vec<String> = Vec::new();
    let mut revoked = false;
    let mut end = |tokens: Result<TokenSet, CliError>| {
        let done = tokens.and_then(|tokens| {
            let token = (tokens.refresh_token.as_ref()).unwrap_or(&tokens.access_token);
            if tried.contains(token) {
                return Ok(false);
            }
            tried.push(token.clone());
            revoke(t, cfg.revoke_url(), token)
        });
        match done {
            Ok(r) => revoked |= r,
            // Also a sign-in that does not read.
            Err(e) => revoke_error = Some(e),
        }
    };
    // While it is still stored, so a logout that is cut off can be run again.
    if let Some(Ok(tokens)) = read() {
        end(Ok(tokens));
    }
    // Then each sign-in this really deletes: the lock can be another command's,
    // and what that one stores is deleted after it.
    let found = std::cell::RefCell::new(Vec::new());
    let removed = ctx.lock.forget(|| {
        let tokens = read();
        let removed = ctx.vault.delete(&prof.signin)?;
        found.borrow_mut().extend(tokens);
        Ok(removed)
    });
    // Also when the lock was not had in time: the sign-in is gone by then.
    for tokens in found.take() {
        end(tokens);
    }
    let noted = |e: CliError| match &revoke_error {
        Some(why) => e.with_note(format_args!(
            "revoking at Google failed ({}); remove youtube's access at {}",
            why.message(),
            google::PERMISSIONS_URL
        )),
        None => e,
    };
    let removed = removed.map_err(noted)?;
    let change = |now: &mut Config| {
        let prof = ctx.unchanged(now)?;
        // A sign-in finished meanwhile keeps the channel it recorded.
        // `contains` looks for a file; it reads no key.
        if !ctx.vault.contains(&prof.signin)? {
            now.set_channel_of(&prof.name, None)?;
        }
        if !a.forget {
            return Ok((false, (prof.name, false, None)));
        }
        // The earlier config's copy goes with the adopted profile's sign-in
        // or with the client, and stays when neither does.
        let adopted = now.profiles.legacy_credential(&prof.name).is_some();
        // A client stored meanwhile stays, with its secret, and so does one
        // another sign-in needs.
        if now.client_id.is_some() && now.client_id != cfg.client_id {
            let why = "another command stored a different client while this one ran";
            return Ok((adopted, (prof.name, false, Some(why.to_string()))));
        }
        if let Some(why) = client_kept(ctx, now)? {
            let stored = now.client_id.is_some() || ctx.vault.contains(vault::CLIENT_SECRET)?;
            return Ok((adopted, (prof.name, false, stored.then_some(why))));
        }
        let had_id = now.client_id.take().is_some();
        let had_secret = ctx.vault.delete(vault::CLIENT_SECRET)?;
        Ok((true, (prof.name, had_id || had_secret, None)))
    };
    let (name, client_removed, client_kept) = if a.forget {
        // Under the refresh lock no renewal stores a sign-in while the entries
        // are listed. A sign-in stored after that meets the config without
        // its client, refuses and takes itself back (`undo_signin`).
        ctx.lock
            .hold(|| crate::config::update_dropping_copy(&ctx.store, change))
            .map_err(noted)?
    } else {
        ctx.update_config(change).map_err(noted)?.1
    };
    let key_removed = a.forget && ctx.vault.clear_if_empty()?;
    let mut v = json!({
        "profile": name.as_str(),
        "removed": removed,
        "revoked": revoked,
        "client_removed": client_removed,
        "vault_key_removed": key_removed,
    });
    if let Some(e) = &revoke_error {
        v["revoke_error"] = json!(e.message());
    }
    if let Some(why) = client_kept {
        v["client_kept"] = json!(why);
    }
    Ok(v)
}

/// Why `--forget` leaves the shared OAuth client, or `None` when nothing
/// needs it. Every sign-in does, whether or not a configured profile names it
/// (one not yet adopted, one `profiles leftovers` lists), so this goes
/// by the vault's entries and not by the profiles. An upload ledger does not.
/// Reads the key only when there are entries besides the client's secret.
fn client_kept(ctx: &Ctx, cfg: &Config) -> Result<Option<String>, CliError> {
    let files = ctx.vault.count()?;
    if files == usize::from(ctx.vault.contains(vault::CLIENT_SECRET)?) {
        return Ok(None);
    }
    let names = match ctx.vault.names() {
        Ok(names) => names,
        Err(e) => {
            return Ok(Some(format!(
                "whether another sign-in needs it could not be read ({e}); the vault's files are \
                 in {}",
                ctx.vault.place()
            )))
        }
    };
    // By the name its profile has now; one no profile has keeps its storage
    // name, as `profiles leftovers` shows it.
    let held = |entry: &str| {
        let of = |n: &&ProfileName| {
            ProfileUse::of(&cfg.profiles, (*n).clone()).is_ok_and(|p| p.signin == entry)
        };
        cfg.profiles.names().find(of).map(ToString::to_string)
    };
    let signins: Vec<String> = names
        .iter()
        .filter_map(|n| match n.as_str() {
            vault::SIGNIN => Some("the one from before profiles".to_string()),
            n => n
                .strip_suffix("/signin")
                .map(|storage| held(n).unwrap_or_else(|| storage.to_string())),
        })
        .collect();
    if !signins.is_empty() {
        return Ok(Some(format!(
            "other sign-ins need it ({})",
            signins.join(", ")
        )));
    }
    let unreadable = files.saturating_sub(names.len());
    Ok((unreadable > 0).then(|| {
        format!(
            "{unreadable} file(s) in the vault do not decrypt and may be sign-ins; they are in \
             {}, to delete there by hand",
            ctx.vault.place()
        )
    }))
}

/// RFC 7009 revocation. `true` when Google revoked it, `false` when it was
/// already gone (400 `invalid_token`).
fn revoke<T: Transport>(t: &T, url: &str, token: &str) -> Result<bool, CliError> {
    let req = HttpRequest::new("POST", url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .user_agent(BIN, env!("CARGO_PKG_VERSION"))
        .body(format!("token={}", percent_encode(token)));
    let resp = block_on(t.send(req))?;
    match resp.status {
        200..=299 => Ok(true),
        400 => Ok(false),
        s => Err(CliError::Upstream(format!(
            "Google's revocation answered HTTP {s}"
        ))),
    }
}

fn set_client(ctx: &Ctx, a: &SetClientArgs) -> Result<(), CliError> {
    if a.json_stdin || a.stdin {
        // Before the secret is read: whether it could be stored.
        ctx.vault.before_signin()?;
    }
    let (id, secret) = if a.json_stdin {
        let text = read_stdin()?;
        client_from_json(text.expose(), &|m| ctx.note(m))?
    } else {
        if a.client_id.is_none() && !a.stdin {
            return Err(CliError::Usage(
                "give --client-id, --stdin (the secret), or --json-stdin".into(),
            ));
        }
        let secret = if a.stdin {
            let s = read_stdin()?;
            let s = s.expose().trim().to_string();
            if s.is_empty() {
                return Err(CliError::Usage("no secret on standard input".into()));
            }
            Some(Secret::new(s))
        } else {
            None
        };
        (a.client_id.clone(), secret)
    };
    // Refuse a bad id before the secret is stored.
    if let Some(id) = &id {
        Config::default().set("client_id", id)?;
    }
    if let Some(s) = &secret {
        ctx.vault.write(vault::CLIENT_SECRET, s)?;
    }
    let client_id = ctx.update_config(|cfg| {
        if let Some(id) = &id {
            cfg.set("client_id", id)?;
        }
        Ok(cfg.client_id.clone())
    })?;
    output::emit(
        ctx.json(),
        "auth-set-client",
        json!({
            "client_id": client_id,
            "secret_stored": secret.is_some(),
        }),
        |v| {
            println!(
                "OAuth client {} set{}",
                v["client_id"].as_str().unwrap_or("-"),
                if v["secret_stored"] == true {
                    "; its secret is in the Keychain vault"
                } else {
                    ""
                }
            )
        },
    );
    Ok(())
}

/// The id and secret from the JSON Google Cloud offers for a client.
pub fn client_from_json(
    text: &str,
    note: &dyn Fn(&str),
) -> Result<(Option<String>, Option<Secret>), CliError> {
    let v: Value = serde_json::from_str(text)
        .map_err(|_| CliError::Usage("standard input is not the client's JSON file".into()))?;
    let c = v.get("installed").or_else(|| v.get("web")).ok_or_else(|| {
        CliError::Usage(
            "the JSON has no `installed` client: download the Desktop app client's JSON".into(),
        )
    })?;
    if v.get("installed").is_none() {
        note("note: this is a Web application client; youtube expects a Desktop app client");
    }
    let id = c["client_id"].as_str().unwrap_or_default().to_string();
    let secret = c["client_secret"].as_str().unwrap_or_default().to_string();
    if id.is_empty() || secret.is_empty() {
        return Err(CliError::Usage(
            "the JSON lacks client_id or client_secret".into(),
        ));
    }
    Ok((Some(id), Some(Secret::new(secret))))
}

fn read_stdin() -> Result<Secret, CliError> {
    let mut s = String::new();
    std::io::stdin()
        .take(64 * 1024)
        .read_to_string(&mut s)
        .map_err(|e| CliError::Usage(format!("reading standard input: {e}")))?;
    Ok(Secret::new(s))
}

/// Drop `null` members, which the output contract leaves out.
pub fn strip_nulls(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        o.retain(|_, x| !x.is_null());
    }
}
