//! `youtube quota`: what each command costs, from YouTube's published
//! costs. Makes no request; YouTube reports no usage to the API.

use pk_cli_core::{output, CliError};
use serde_json::{json, Value};

use crate::google::{DAILY_UNITS, DAILY_UPLOADS};

/// Each command, what it calls, and about what it costs in units.
pub const COSTS: &[(&str, &str, &str)] = &[
    (
        "posts create",
        "channels.list, videos.insert, videos.list",
        "1 upload of the daily uploads, and 3 units",
    ),
    (
        "posts list",
        "playlistItems.list, videos.list",
        "about 2 units per 50 videos",
    ),
    ("playlists list","channels.list, playlists.list","1 unit for the channel and 1 unit per page of 50 playlists"),
    ("playlists create-private","channels.list, playlists.list, playlists.insert","1 unit per read or page and 50 units to create. Includes a refresh and verification on writes"),
    ("playlists add","channels.list, playlists.list, videos.list, playlistItems.list, playlistItems.insert","1 unit per read or page and 50 units to add. Includes a refresh and verification on writes"),
    ("posts schedule","channels.list, videos.list, videos.update","2 units for a preview, 3 units for an existing matching time. Scheduling costs 54 to 56 units including the refresh and 1 to 3 verification reads"),
    ("posts thumbnail","channels.list, videos.list, thumbnails.set","2 units for a preview. Replacing the thumbnail costs about 53 units including a refresh"),
    ("posts edit","videos.list, channels.list, videos.list, videos.update, videos.list","1 unit for a preview or unchanged metadata. A change costs 54 to 56 units including 50 for the update and 1 to 3 verification reads"),
    ("studio channel", "channels.list", "1 unit"),
    ("studio check", "channels.list, videos.list", "2 units"),
    ("posts get", "videos.list", "1 unit"),
    (
        "comments list",
        "commentThreads.list, comments.list",
        "1 unit per 100 threads, and 1 per thread with more than 5 replies",
    ),
    (
        "comments unanswered",
        "commentThreads.list (twice), comments.list, videos.list",
        "about 2 units per 100 threads, and 1 per 50 videos",
    ),
    (
        "comments reply",
        "comments.list, commentThreads.list, comments.insert",
        "50 units, and about 5 to check and read back",
    ),
    ("channel, accounts list", "channels.list", "1 unit"),
    (
        "channel set",
        "channels.list, channels.update, channels.list",
        "50 units, and about 2 to read before and after; 1 when nothing would change",
    ),
    ("categories", "videoCategories.list", "1 unit"),
    ("auth login, auth status --check", "channels.list", "1 unit"),
];

pub fn run(json_mode: bool) -> Result<(), CliError> {
    let rows: Vec<Value> = COSTS
        .iter()
        .map(|(cmd, calls, cost)| json!({"command": cmd, "calls": calls, "cost": cost}))
        .collect();
    let doc = json!({
        "daily_units": DAILY_UNITS,
        "daily_uploads": DAILY_UPLOADS,
        "resets": "midnight Pacific time",
        "usage_url": "https://console.cloud.google.com/apis/api/youtube.googleapis.com/quotas",
        "commands": rows,
    });
    output::emit(json_mode, "quota", doc, |v| {
        println!(
            "The project has {} units a day for reads and writes, and {} uploads a day; both \
             reset at midnight Pacific time.",
            v["daily_units"], v["daily_uploads"]
        );
        output::table(
            v["commands"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
        );
        println!(
            "Usage so far today: {}",
            v["usage_url"].as_str().unwrap_or_default()
        );
    });
    Ok(())
}
