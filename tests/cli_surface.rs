//! The binary from outside: every help page, exit codes, the JSON error
//! document, `info`, completions, and the checks that stop a command before
//! the Keychain or the network. Every run gets its own config directory and
//! a Keychain service that holds nothing, so no run reads a real sign-in.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use assert_cmd::Command;
use serde_json::Value;

const HERMETIC: &str = "piekstra.youtube.hermetic-tests";
static RUNS: AtomicUsize = AtomicUsize::new(0);

fn home() -> PathBuf {
    let n = RUNS.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("youtube-surface-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("config")).unwrap();
    d
}

fn yt_in(home: &PathBuf) -> Command {
    let mut c = Command::cargo_bin("youtube").unwrap();
    c.env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("YOUTUBE_KEYCHAIN_SERVICE", HERMETIC);
    c
}

fn yt() -> Command {
    yt_in(&home())
}

/// The profile the surface tests sign nothing into.
const PROFILE: &str = "work";

/// A home with profile `work` configured.
fn profiled_home() -> PathBuf {
    let h = home();
    yt_in(&h)
        .args(["profiles", "add", PROFILE])
        .assert()
        .success();
    h
}

/// A run as profile `work`, in `home`.
fn ytp_in(home: &PathBuf) -> Command {
    let mut c = yt_in(home);
    c.args(["--profile", PROFILE]);
    c
}

fn json_of(out: &[u8]) -> Value {
    serde_json::from_slice(out).unwrap_or_else(|e| {
        panic!(
            "not one JSON document ({e}): {}",
            String::from_utf8_lossy(out)
        )
    })
}

fn run(args: &[&str]) -> (i32, Value, String) {
    output_of(yt().args(args))
}

/// `args` as profile `work`, in a home that has it.
fn run_as_profile(args: &[&str]) -> (i32, Value, String) {
    output_of(ytp_in(&profiled_home()).args(args))
}

fn output_of(c: &mut Command) -> (i32, Value, String) {
    let out = c.output().unwrap();
    let code = out.status.code().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let v = if out.stdout.is_empty() {
        Value::Null
    } else {
        json_of(&out.stdout)
    };
    (code, v, stderr)
}

#[test]
fn every_help_page_renders() {
    for path in [
        vec![],
        vec!["auth"],
        vec!["auth", "login"],
        vec!["auth", "status"],
        vec!["auth", "logout"],
        vec!["auth", "set-client"],
        vec!["auth", "key"],
        vec!["profiles"],
        vec!["profiles", "list"],
        vec!["profiles", "add"],
        vec!["profiles", "rename"],
        vec!["profiles", "remove"],
        vec!["profiles", "adopt"],
        vec!["profiles", "leftovers"],
        vec!["channel"],
        vec!["channel", "show"],
        vec!["channel", "set"],
        vec!["accounts"],
        vec!["accounts", "list"],
        vec!["posts"],
        vec!["posts", "create"],
        vec!["posts", "list"],
        vec!["posts", "get"],
        vec!["setup-check"],
        vec!["studio"],
        vec!["studio", "channel"],
        vec!["studio", "check"],
        vec!["posts", "edit"],
        vec!["posts", "uploads"],
        vec!["posts", "forget"],
        vec!["comments"],
        vec!["comments", "list"],
        vec!["comments", "unanswered"],
        vec!["comments", "reply"],
        vec!["categories"],
        vec!["quota"],
        vec!["api"],
        vec!["config"],
        vec!["config", "set"],
        vec!["self-update"],
        vec!["completions"],
        vec!["info"],
    ] {
        let mut args = path.clone();
        args.push("--help");
        yt().args(&args).assert().success();
    }
}

#[test]
fn info_declares_the_spec_the_profile_and_the_build() {
    let (code, v, _) = run(&["info"]);
    assert_eq!(code, 0);
    assert_eq!(v["schema"], "cli-info/v1");
    assert!(v["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c == "playlists"));
    assert_eq!(v["name"], "youtube");
    assert_eq!(v["auth"]["method"], "browser-session");
    assert_eq!(v["profiles"], serde_json::json!(["social/v1"]));
    assert!(v["build"].is_object());
    yt().arg("--version").assert().success();
    yt().env("NO_COLOR", "1").arg("info").assert().success();
    for shell in ["bash", "zsh", "fish"] {
        yt().args(["completions", shell]).assert().success();
    }
}

#[test]
fn quota_needs_nothing_and_names_the_daily_limits() {
    let (code, v, _) = run(&["quota", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(v["schema"], "quota/v1");
    assert_eq!(v["daily_units"], 10000);
    assert_eq!(v["daily_uploads"], 100);
}

#[test]
fn signed_out_reads_are_exit_3_with_the_sign_in_as_remedy() {
    for args in [
        vec!["posts", "list", "--json"],
        vec!["studio", "channel", "--json"],
        vec![
            "posts",
            "edit",
            "vid00000001",
            "--title",
            "A title",
            "--dry-run",
            "--json",
        ],
        vec!["studio", "check", "vid00000001", "--json"],
        vec!["posts", "get", "vid00000001", "--json"],
        vec!["comments", "unanswered", "--json"],
        vec!["comments", "list", "vid00000001", "--json"],
        vec!["channel", "--json"],
        vec!["channel", "show", "--json"],
        vec![
            "channel",
            "set",
            "--description",
            "x",
            "--dry-run",
            "--json",
        ],
        vec!["accounts", "list", "--json"],
        vec!["categories", "--json"],
    ] {
        let (code, v, _) = run_as_profile(&args);
        assert_eq!(code, 3, "{args:?}");
        assert!(
            v["error"]["remedy"]
                .as_str()
                .unwrap()
                .contains("youtube --profile work auth login"),
            "{args:?}"
        );
    }
    let (code, v, _) = run_as_profile(&["auth", "status", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(v["schema"], "auth-status/v1");
    assert_eq!(v["profile"], "work");
    assert_eq!(v["authenticated"], false);
    assert_eq!(v["method"], "browser-session");
    assert_eq!(v["client_configured"], false);
}

#[test]
fn sign_in_needs_a_client_first() {
    let (code, v, _) = run_as_profile(&["auth", "login", "--no-browser", "--json"]);
    assert_eq!(code, 2);
    assert!(v["error"]["remedy"]
        .as_str()
        .unwrap()
        .contains("set-client"));
    let (code, _, _) = run(&[
        "auth",
        "set-client",
        "--client-id",
        "not-a-client",
        "--json",
    ]);
    assert_eq!(code, 2);
}

#[test]
fn bad_arguments_stop_before_anything_is_read() {
    let h = profiled_home();
    let clip = h.join("clip.mp4");
    std::fs::write(&clip, vec![0u8; 1000]).unwrap();
    let gif = h.join("clip.gif");
    std::fs::write(&gif, vec![0u8; 10]).unwrap();
    let clip = clip.to_str().unwrap();
    let cases: Vec<Vec<&str>> = vec![
        vec![
            "posts",
            "create",
            "/nonexistent/clip.mp4",
            "--caption",
            "x",
            "--privacy",
            "public",
        ],
        vec![
            "posts",
            "create",
            gif.to_str().unwrap(),
            "--caption",
            "x",
            "--privacy",
            "public",
        ],
        vec!["posts", "create", clip, "--caption", "x"],
        vec![
            "posts",
            "create",
            clip,
            "--caption",
            "x",
            "--privacy",
            "everyone",
        ],
        vec![
            "posts",
            "create",
            clip,
            "--caption",
            "x",
            "--publish-at",
            "2020-01-01T00:00:00Z",
        ],
        vec![
            "posts",
            "create",
            clip,
            "--caption",
            "x",
            "--publish-at",
            "next week",
        ],
        vec![
            "posts",
            "create",
            clip,
            "--caption",
            "x",
            "--privacy",
            "public",
            "--publish-at",
            "2099-01-01T00:00:00Z",
        ],
        vec![
            "posts",
            "create",
            clip,
            "--caption",
            "<b>x</b>",
            "--privacy",
            "public",
        ],
        vec![
            "posts",
            "create",
            clip,
            "--caption",
            "x",
            "--privacy",
            "public",
            "--category",
            "music",
        ],
        vec!["posts", "list", "--since", "2026-13-01"],
        vec!["posts", "list", "--limit", "0"],
        vec!["studio", "check", "../../path"],
        vec!["studio", "check", "too-short"],
        vec!["posts", "edit", "vid00000001", "--title", "  ", "--dry-run"],
        vec!["posts", "edit", "vid00000001", "--dry-run"],
        vec![
            "posts",
            "schedule",
            "vid00000001",
            "--publish-at",
            "2000-01-01T00:00Z",
            "--dry-run",
        ],
        vec!["posts", "thumbnail", "vid00000001", clip, "--dry-run"],
        vec![
            "studio",
            "check",
            "vid00000001",
            "--draft",
            "missing-file.json",
        ],
        vec!["posts", "get", "../../channels"],
        vec!["posts", "forget", "abc"],
        vec!["comments", "reply", "Ugtestthread0001", "hello"],
        vec![
            "comments",
            "reply",
            "vid00000001",
            "Ugtestthread0001",
            "hello",
            "--post",
            "vid00000002",
        ],
        vec![
            "comments",
            "reply",
            "vid00000001",
            "Ugtestthread0001",
            "   ",
        ],
        vec!["channel", "set"],
        vec![
            "channel",
            "set",
            "--description-file",
            "/nonexistent/bio.txt",
        ],
        vec!["channel", "set", "--keyword", "say \"hi\""],
        vec!["channel", "set", "--language", "e n"],
        vec!["channel", "set", "--keyword", "a", "--no-keywords"],
        vec!["categories", "--region", "USA"],
        vec!["api", "PATCH", "channels"],
        vec![
            "api",
            "GET",
            "https://elsewhere.example/youtube/v3/channels",
        ],
        vec!["api", "GET", "../oauth2/v3/userinfo"],
        vec![
            "config",
            "set",
            "api_base",
            "https://elsewhere.example/youtube/v3",
        ],
        vec!["config", "set", "time_zone", "Mars/Olympus"],
        vec!["config", "set", "nope", "1"],
    ];
    for args in cases {
        let out = ytp_in(&h).args(&args).arg("--json").output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        // Stopped by the argument, not by a missing profile.
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("needs `--profile <NAME>`"),
            "{args:?}"
        );
        // Ours carry the JSON error document; clap's own (a missing or
        // conflicting flag) print usage on stderr, the family's default.
        if out.stdout.is_empty() {
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("Usage"),
                "{args:?}"
            );
        } else {
            assert!(
                json_of(&out.stdout)["error"]["message"].is_string(),
                "{args:?}"
            );
        }
    }
}

#[test]
fn a_dry_run_upload_needs_no_sign_in() {
    let h = profiled_home();
    let clip = h.join("clip.mp4");
    std::fs::write(&clip, vec![0u8; 4096]).unwrap();
    let out = ytp_in(&h)
        .args([
            "posts",
            "create",
            clip.to_str().unwrap(),
            "--caption",
            "Title line\nMore.",
            "--privacy",
            "unlisted",
            "--tag",
            "pixoo,test",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out.stdout);
    assert_eq!(v["schema"], "post-create/v1");
    assert_eq!(v["status"], "dry_run");
    assert_eq!(v["title"], "Title line");
    assert_eq!(
        v["request"]["snippet"]["tags"],
        serde_json::json!(["pixoo", "test"])
    );
    assert_eq!(v["request"]["status"]["privacyStatus"], "unlisted");
}

#[test]
fn config_round_trips_and_shows_no_secret() {
    let h = profiled_home();
    yt_in(&h)
        .args([
            "config",
            "set",
            "client_id",
            "000-test.apps.googleusercontent.com",
        ])
        .assert()
        .success();
    yt_in(&h)
        .args(["config", "set", "made_for_kids", "false"])
        .assert()
        .success();
    yt_in(&h)
        .args(["config", "set", "time_zone", "Asia/Tokyo"])
        .assert()
        .success();
    let out = yt_in(&h)
        .args(["config", "show", "--json"])
        .output()
        .unwrap();
    let v = json_of(&out.stdout);
    assert_eq!(v["schema"], "config/v1");
    assert_eq!(v["client_id"], "000-test.apps.googleusercontent.com");
    yt_in(&h)
        .args(["config", "unset", "client_id"])
        .assert()
        .success();
    let out = yt_in(&h)
        .args(["config", "path", "--json"])
        .output()
        .unwrap();
    assert!(json_of(&out.stdout)["path"]
        .as_str()
        .unwrap()
        .ends_with("config.json"));
    // Signed out, but the client is set: status says so without a read.
    yt_in(&h)
        .args([
            "config",
            "set",
            "client_id",
            "000-test.apps.googleusercontent.com",
        ])
        .assert()
        .success();
    let out = ytp_in(&h)
        .args(["auth", "status", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_of(&out.stdout)["client_configured"], true);
}

#[test]
fn a_write_signed_out_stops_before_the_prompt() {
    let h = profiled_home();
    let clip = h.join("clip.mp4");
    std::fs::write(&clip, vec![0u8; 1000]).unwrap();
    let out = ytp_in(&h)
        .args([
            "posts",
            "create",
            clip.to_str().unwrap(),
            "--caption",
            "x",
            "--privacy",
            "public",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let out = ytp_in(&h)
        .args([
            "comments",
            "reply",
            "vid00000001",
            "Ugtestthread0001",
            "hello",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let out = ytp_in(&h)
        .args(["channel", "set", "--description", "x", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
}

/// Every command that touches the channel or its sign-in.
const ACCOUNT_COMMANDS: &[&[&str]] = &[
    &["setup-check"],
    &["studio", "channel"],
    &["studio", "check", "vid00000001"],
    &[
        "posts",
        "edit",
        "vid00000001",
        "--description",
        "sample",
        "--dry-run",
    ],
    &["auth", "login", "--no-browser"],
    &["auth", "status"],
    &["auth", "status", "--check"],
    &["auth", "logout"],
    &["auth", "key", "--no-dialog"],
    &["channel"],
    &["channel", "set", "--description", "x", "--dry-run"],
    &["accounts", "list"],
    &["playlists", "list"],
    &[
        "playlists",
        "create-private",
        "--title",
        "Sample",
        "--dry-run",
    ],
    &["playlists", "add", "PLtest", "vid00000002", "--dry-run"],
    &["posts", "list"],
    &["posts", "get", "vid00000001"],
    &["posts", "uploads"],
    &["posts", "forget", "abc", "--dry-run"],
    &[
        "posts",
        "create",
        "/nonexistent/clip.mp4",
        "--caption",
        "x",
        "--privacy",
        "public",
        "--dry-run",
    ],
    &["comments", "list", "vid00000001"],
    &["comments", "unanswered"],
    &["comments", "reply", "vid00000001", "Ugtestthread0001", "hi"],
    &["categories"],
    &["api", "GET", "channels?part=id&mine=true"],
];

#[test]
fn an_account_command_without_profile_is_exit_2_listing_the_profiles() {
    // None configured: the remedy names `profiles add` and `adopt`.
    for args in ACCOUNT_COMMANDS {
        let (code, v, _) = run(&[args, &["--json"][..]].concat());
        assert_eq!(code, 2, "{args:?}");
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains("--profile <NAME>"), "{args:?}: {msg}");
        let remedy = v["error"]["remedy"].as_str().unwrap();
        for c in [
            "youtube profiles add <NAME>",
            "youtube profiles adopt <NAME>",
        ] {
            assert!(remedy.contains(c), "{args:?}: {remedy}");
        }
    }
    // Two configured, none named: both listed, neither picked.
    let h = profiled_home();
    yt_in(&h)
        .args(["profiles", "add", "home"])
        .assert()
        .success();
    for args in ACCOUNT_COMMANDS {
        let out = yt_in(&h).args(*args).arg("--json").output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let msg = json_of(&out.stdout)["error"]["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(msg.contains("home, work"), "{args:?}: {msg}");
    }
    // A lone profile is not picked either.
    let h = profiled_home();
    let out = yt_in(&h)
        .args(["posts", "list", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    // An unknown one is refused.
    let out = yt_in(&h)
        .args(["--profile", "nope", "posts", "list", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn commands_that_touch_no_account_need_no_profile() {
    let h = home();
    for args in [
        vec!["info"],
        vec!["quota", "--json"],
        vec!["completions", "zsh"],
        vec!["config", "path", "--json"],
        vec!["config", "show", "--json"],
        vec!["config", "set", "time_zone", "Asia/Tokyo"],
        vec!["config", "unset", "time_zone"],
        vec![
            "auth",
            "set-client",
            "--client-id",
            "000-test.apps.googleusercontent.com",
        ],
        vec!["profiles", "list", "--json"],
    ] {
        yt_in(&h).args(&args).assert().success();
    }
    yt_in(&h).arg("--version").assert().success();
}

/// Put a file where the vault keeps the entry `name`, as the CLI did for
/// its one sign-in before profiles. Only its presence is read.
fn plant_vault_entry(home: &std::path::Path, name: &str) {
    use sha2::{Digest, Sha256};
    let dir = home
        .join("config")
        .join("youtube")
        .join(format!("vault.{HERMETIC}"));
    std::fs::create_dir_all(&dir).unwrap();
    let digest = Sha256::new()
        .chain_update(b"pk-cli-vault/1\0")
        .chain_update(name.as_bytes())
        .finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(dir.join(format!("{hex}.pkv")), b"not read").unwrap();
}

fn profile_names(home: &PathBuf) -> Vec<String> {
    let out = yt_in(home)
        .args(["profiles", "list", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v = json_of(&out.stdout);
    assert_eq!(v["schema"], "profile-list/v1");
    v["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn profiles_list_add_rename_remove() {
    let h = home();
    assert!(profile_names(&h).is_empty());
    let out = yt_in(&h)
        .args(["profiles", "add", "work", "--json"])
        .output()
        .unwrap();
    let v = json_of(&out.stdout);
    assert_eq!(v["schema"], "profile-change/v1");
    assert_eq!(v["action"], "added");
    yt_in(&h)
        .args(["profiles", "add", "home"])
        .assert()
        .success();
    assert_eq!(profile_names(&h), ["home", "work"]);
    // The config's lock is under this run's HOME, never the real one.
    let locks = std::fs::read_dir(h.join(".config").join("youtube"))
        .unwrap()
        .filter(|f| {
            let name = f.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".lock")
        })
        .count();
    assert_eq!(locks, 1);
    // A name taken, malformed, or kept for youtube's own entries.
    for name in ["work", "Work", "client", "upload"] {
        yt_in(&h).args(["profiles", "add", name]).assert().code(2);
    }
    yt_in(&h)
        .args(["profiles", "rename", "home", "own"])
        .assert()
        .success();
    assert_eq!(profile_names(&h), ["own", "work"]);
    yt_in(&h)
        .args(["profiles", "rename", "own", "work"])
        .assert()
        .code(2);
    // A removal asks; a script without --force is refused (exit 6).
    yt_in(&h)
        .args(["profiles", "remove", "own"])
        .assert()
        .code(6);
    yt_in(&h)
        .args(["profiles", "remove", "own", "--force"])
        .assert()
        .success();
    assert_eq!(profile_names(&h), ["work"]);
    yt_in(&h)
        .args(["profiles", "remove", "own", "--force"])
        .assert()
        .code(2);
}

#[test]
fn adopt_names_the_earlier_sign_in_without_reading_the_keychain() {
    let h = home();
    // Nothing kept from before profiles: nothing to adopt.
    yt_in(&h)
        .args(["profiles", "adopt", "work"])
        .assert()
        .code(2);
    plant_vault_entry(&h, "signin");
    // A config as 0.1 wrote it: `adopt` is the first write over it.
    let config = h.join("config").join("youtube").join("config.json");
    let earlier = r#"{"time_zone": "Asia/Tokyo"}"#;
    std::fs::write(&config, earlier).unwrap();
    let out = yt_in(&h)
        .args(["profiles", "adopt", "work", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(json_of(&out.stdout)["action"], "adopted");
    let copy = config.with_file_name("config.json.pre-profiles");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), earlier);
    assert_eq!(profile_names(&h), ["work"]);
    let cfg: Value = serde_json::from_slice(
        &std::fs::read(h.join("config").join("youtube").join("config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(cfg["profiles"]["work"]["legacy_credential"], "signin");
    // Again: unchanged. Under another name: refused, it has an owner.
    let out = yt_in(&h)
        .args(["profiles", "adopt", "work", "--json"])
        .output()
        .unwrap();
    assert_eq!(json_of(&out.stdout)["action"], "unchanged");
    yt_in(&h)
        .args(["profiles", "adopt", "home"])
        .assert()
        .code(2);
    // The adopted profile's earlier channel (none recorded here) reads as
    // signed out, naming its own sign-in command.
    let (code, v, _) = output_of(ytp_in(&h).args(["posts", "list", "--json"]));
    assert_eq!(code, 3);
    assert!(v["error"]["remedy"]
        .as_str()
        .unwrap()
        .contains("youtube --profile work auth login"));
    // A rename keeps it pointing at the same entry.
    yt_in(&h)
        .args(["profiles", "rename", "work", "home"])
        .assert()
        .success();
    let cfg: Value = serde_json::from_slice(
        &std::fs::read(h.join("config").join("youtube").join("config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(cfg["profiles"]["home"]["legacy_credential"], "signin");
}

#[test]
fn no_message_or_help_names_an_account_command_without_profile() {
    fn files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        for f in std::fs::read_dir(dir).unwrap() {
            let p = f.unwrap().path();
            if p.is_dir() {
                files(&p, out);
            } else {
                out.push(p);
            }
        }
    }
    let mut sources = Vec::new();
    files(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut sources,
    );
    assert!(sources.len() > 10);
    for p in sources {
        // One run of text: a message wraps with a backslash, help with `///`.
        let text: String = std::fs::read_to_string(&p)
            .unwrap()
            .lines()
            .filter(|l| !l.trim_start().starts_with("//!"))
            .map(|l| l.trim().trim_start_matches("///").trim_end_matches('\\'))
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ");
        for bin in ["youtube ", "{BIN} "] {
            for cmd in [
                "auth login",
                "auth status",
                "auth logout",
                "auth key",
                "channel",
                "accounts",
                "posts",
                "comments",
                "categories",
                "api",
            ] {
                let bare = format!("`{bin}{cmd}");
                assert!(!text.contains(&bare), "{}: {bare}", p.display());
            }
        }
    }
}

#[test]
fn setup_starts_with_the_client_for_an_empty_profile() {
    let (code, report, _) = run_as_profile(&["setup-check", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(report["schema"], "setup-check/v1");
    assert_eq!(report["steps"][0]["done"], false);
    assert_eq!(report["next"], report["steps"][0]["action"]);
}

#[test]
fn edit_refusal_omits_the_proposed_description() {
    let h = profiled_home();
    let file = h.join("config/youtube/config.json");
    let mut cfg = json_of(&std::fs::read(&file).unwrap());
    cfg["profiles"][PROFILE]["channel"] =
        serde_json::json!({"id":"sample","title":"Sample","uploads":"sample"});
    std::fs::write(file, cfg.to_string()).unwrap();
    let (code, doc, stderr) = output_of(ytp_in(&h).args([
        "posts",
        "edit",
        "vid00000002",
        "--description",
        "sentinel-unpublished",
        "--json",
    ]));
    assert_eq!(code, 6);
    assert!(!doc.to_string().contains("sentinel-unpublished"));
    assert!(!stderr.contains("sentinel-unpublished"));
}
