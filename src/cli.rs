//! The command tree.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;
use pk_cli_config::profile::command::ProfilesCommand;
use pk_cli_config::profile::ProfileArg;
use pk_cli_core::CommonArgs;
use pk_cli_selfupdate::SelfUpdateArgs;

/// Post videos to your own YouTube channel, list them with their counts,
/// and answer comments, through the YouTube Data API v3. Unofficial; not
/// affiliated with or endorsed by YouTube or Google.
///
/// Every command that touches a channel takes `--profile <NAME>` (one
/// channel per profile; `youtube profiles list` names them). There is no
/// default profile.
#[derive(Parser, Debug)]
#[command(name = "youtube", version, long_version = pk_cli_core::version!(), about, long_about = None)]
pub struct Cli {
    #[command(flatten)]
    pub common: CommonArgs,

    /// `--profile <NAME>`: the channel a command acts on. Required by every
    /// command that touches a channel or its sign-in; there is no default.
    #[command(flatten)]
    pub profile: ProfileArg,

    /// Config file location (default ~/.config/youtube/config.json).
    #[arg(long, global = true, value_name = "PATH", env = "YOUTUBE_CONFIG")]
    pub config: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum StudioCmd {
    /// Check long upload access on the signed-in channel (studio-channel/v1, 1 unit).
    Channel,
    /// Inspect processing, visibility, audience and source media (studio-check/v1, 2 units).
    /// Copyright claims and playback still require Studio review.
    Check {
        id: String,
        /// Compare the request in a saved upload dry run with the local upload ledger.
        #[arg(long, value_name = "FILE")]
        draft: Option<PathBuf>,
        /// Also open the verified video's details in the default browser.
        #[arg(long)]
        open: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Check saved setup steps and show the next action without contacting the provider.
    SetupCheck,
    /// Sign in to the Google account that owns the channel, store the OAuth
    /// client, and the stored sign-in.
    #[command(subcommand)]
    Auth(AuthCmd),
    /// The profiles (one channel each) this install keeps: list, add,
    /// rename, remove, adopt, leftovers. Needs no --profile.
    #[command(subcommand)]
    Profiles(ProfilesCommand),
    /// The signed-in channel: its id, handle, address, description,
    /// keywords and counts (channel/v1), 1 unit; `channel set` changes the
    /// description and keywords.
    Channel(ChannelArgs),
    /// Check channel eligibility and review an upload with YouTube Studio links.
    #[command(subcommand)]
    Studio(StudioCmd),
    /// List owned playlists and prepare a private collection.
    #[command(subcommand)]
    Playlists(PlaylistsCmd),
    /// The signed-in channel as social/v1's account list (account-list/v1).
    /// 1 unit.
    #[command(subcommand)]
    Accounts(AccountsCmd),
    /// The channel's videos: post one, list them with their counts, read
    /// one, and the local upload ledger.
    #[command(subcommand)]
    Posts(PostsCmd),
    /// Comments on the channel's videos: read them, see which wait for an
    /// answer, and reply.
    #[command(subcommand)]
    Comments(CommentsCmd),
    /// The video categories `posts create --category` takes, for a region.
    /// 1 unit.
    Categories(CategoriesArgs),
    /// What each command costs against the project's daily YouTube quota
    /// (quota/v1). Makes no request.
    Quota,
    /// One request to the YouTube Data API as the signed-in channel:
    /// `youtube --profile <NAME> api GET 'channels?part=snippet&mine=true'`.
    /// A method other than GET asks first unless --force.
    Api(ApiArgs),
    /// Non-secret settings: the OAuth client id and defaults for new posts,
    /// shared by every profile. Needs no --profile.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Update to the latest release from GitHub.
    SelfUpdate(SelfUpdateArgs),
    /// Print a shell completion script.
    Completions { shell: Shell },
    /// Machine-readable capability discovery (cli-info/v1).
    Info,
}

#[derive(Subcommand, Debug)]
pub enum AuthCmd {
    /// Sign in on Google's page as the account that owns the channel and
    /// allow youtube to upload, to read and answer comments, and to change
    /// the channel's description (PKCE, a redirect to this machine).
    Login(LoginArgs),
    /// Whether a sign-in is stored and which channel it is (auth-status/v1).
    /// Reads the Keychain only with --check.
    Status(StatusArgs),
    /// Remove the profile's stored sign-in and revoke it at Google. --forget
    /// also removes the OAuth client, which every profile shares, once no
    /// other sign-in needs it.
    Logout(LogoutArgs),
    /// Store the OAuth client: its id in the config, its secret, read from
    /// standard input, in the Keychain vault. Every profile signs in through
    /// it, so it needs no --profile.
    SetClient(SetClientArgs),
    /// Read the vault's key from the Keychain past every cache and say
    /// whether macOS had to ask (auth-key/v1). The first command to run
    /// after an install; answer its dialog with Always Allow.
    Key(pk_cli_auth::key::KeyArgs),
}

#[derive(Args, Debug)]
pub struct LoginArgs {
    /// The Google account to suggest on Google's page (an email address).
    #[arg(long, value_name = "EMAIL")]
    pub login_hint: Option<String>,
    /// Print the sign-in address instead of opening the browser.
    #[arg(long)]
    pub no_browser: bool,
    /// How long to wait for the sign-in to finish, in minutes.
    #[arg(long, value_name = "MIN", default_value_t = 10)]
    pub timeout: u64,
}

#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Also renew the access token if due and read the channel: one request
    /// (1 unit), which reads the Keychain.
    #[arg(long)]
    pub check: bool,
}

#[derive(Args, Debug)]
pub struct LogoutArgs {
    /// Keep the grant at Google: remove the sign-in from this machine only.
    #[arg(long)]
    pub keep_grant: bool,
    /// Also remove the OAuth client (its id and secret) when no other sign-in
    /// is left to need it, and the vault's Keychain key when the vault is
    /// empty. The profile's upload ledger stays; `profiles remove` deletes it.
    #[arg(long)]
    pub forget: bool,
}

#[derive(Args, Debug)]
pub struct SetClientArgs {
    /// The Desktop OAuth client id (`….apps.googleusercontent.com`).
    #[arg(long, value_name = "ID")]
    pub client_id: Option<String>,
    /// Read the client secret from standard input (never from an argument).
    #[arg(long)]
    pub stdin: bool,
    /// Read the client id and secret from the JSON file Google Cloud offers
    /// to download for the client (`client_secret_….json`), from standard
    /// input.
    #[arg(long, conflicts_with_all = ["client_id", "stdin"])]
    pub json_stdin: bool,
}

#[derive(Subcommand, Debug)]
pub enum PostsCmd {
    /// Schedule a processed private video for public release. Never replaces another time.
    Schedule {
        id: String,
        /// Future RFC 3339 timestamp, or a local time in the configured zone.
        #[arg(long)]
        publish_at: String,
        /// Check the video and preview without scheduling.
        #[arg(long)]
        dry_run: bool,
        /// Skip confirmation for this public release.
        #[arg(long)]
        force: bool,
    },
    /// Set the cover of a processed private video. YouTube decides thumbnail eligibility.
    Thumbnail {
        id: String,
        /// JPEG or PNG file.
        image: std::path::PathBuf,
        /// Check the file and video without uploading.
        #[arg(long)]
        dry_run: bool,
        /// Skip confirmation.
        #[arg(long)]
        force: bool,
    },
    /// Edit a video's title, description or both, preserving other snippet settings.
    Edit {
        id: String,
        /// Replacement title, up to 100 characters without angle brackets.
        #[arg(long, required_unless_present = "description")]
        title: Option<String>,
        /// Replacement description, up to 5,000 UTF-8 bytes without angle brackets.
        /// Pass an empty string to clear the description.
        #[arg(long, alias = "caption")]
        description: Option<String>,
        /// Read and preview the changes without updating the video.
        #[arg(long)]
        dry_run: bool,
        /// Skip confirmation. Required for noninteractive updates.
        #[arg(long)]
        force: bool,
    },
    /// Upload a video with its caption, now or at a set time
    /// (post-create/v1). Asks first unless --force. A rerun with the same
    /// file resumes an interrupted upload, and refuses a finished one
    /// unless --again. Costs one of the project's 100 uploads a day, and 2
    /// units to check the channel and read the result back.
    Create(CreateArgs),
    /// The channel's videos, newest first, with their counts
    /// (post-list/v1). About 2 units per 50 videos.
    #[command(visible_alias = "ls")]
    List(ListArgs),
    /// One video with its counts (post/v1). 1 unit.
    Get {
        /// The video's id.
        id: String,
    },
    /// The local upload ledger: files sent from this machine, finished or
    /// still open (upload-list/v1). Also lists posts to this channel that a
    /// ledger no profile has holds (`ownerless`); `posts forget` does not
    /// remove those, see `posts recover`. Makes no request.
    Uploads,
    /// Add the entries of an upload ledger no profile has, as a lost config
    /// leaves behind, to this profile's (upload-ledger-recovered/v1). Only
    /// those of the profile's channel, so it has to be signed in. The other
    /// ledger stays. Makes no request.
    Recover {
        /// The storage name `profiles leftovers` lists, or `upload` for the
        /// ledger from before profiles.
        storage_name: String,
        /// Take the entries that do not name a channel too, as versions
        /// before 0.2.0 wrote them: they can be another channel's. An upload
        /// still open among them is not resumed.
        #[arg(long)]
        include_no_channel: bool,
    },
    /// Remove a file's entry from the upload ledger, so the next `posts
    /// create` of it starts over. Touches nothing on YouTube.
    Forget {
        /// The file's SHA-256, as `posts uploads` lists it for this
        /// profile's own entries.
        sha256: String,
        /// Say what would be removed, without removing it.
        #[arg(long)]
        dry_run: bool,
        /// Remove it without asking.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args, Debug)]
pub struct CreateArgs {
    /// The video file: MP4 (H.264 and AAC) is what YouTube prefers. A
    /// vertical or square video of 3 minutes or less is a Short.
    pub video: PathBuf,
    /// The caption, which becomes the description. Its first line is the
    /// title unless --title says otherwise.
    #[arg(long, value_name = "TEXT", required_unless_present = "caption_file")]
    pub caption: Option<String>,
    /// Read the caption from a file (UTF-8).
    #[arg(long, value_name = "PATH", conflicts_with = "caption")]
    pub caption_file: Option<PathBuf>,
    /// The title, at most 100 characters.
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,
    /// Who sees it once uploaded: public, unlisted or private. Required
    /// unless --publish-at.
    #[arg(long, value_name = "PRIVACY", required_unless_present = "publish_at")]
    pub privacy: Option<String>,
    /// Keep it private until this time, then publish it: RFC 3339
    /// (2026-12-20T18:00:00-05:00), or a local time (2026-12-20T18:00) in
    /// the configured time_zone, else this machine's.
    #[arg(long, value_name = "TIME", conflicts_with = "privacy")]
    pub publish_at: Option<String>,
    /// A tag; repeat it or separate tags with commas.
    #[arg(long = "tag", value_name = "TAG")]
    pub tags: Vec<String>,
    /// The category id (`youtube --profile <NAME> categories`); default the configured
    /// category_id, else YouTube's.
    #[arg(long, value_name = "ID")]
    pub category: Option<String>,
    /// The language of the title, caption and audio (BCP-47, `en`).
    #[arg(long, value_name = "TAG")]
    pub language: Option<String>,
    /// Declare the video made for kids (comments are then off). Default:
    /// the configured made_for_kids, else not made for kids.
    #[arg(long, conflicts_with = "not_made_for_kids")]
    pub made_for_kids: bool,
    /// Declare the video not made for kids.
    #[arg(long)]
    pub not_made_for_kids: bool,
    /// Declare realistic altered or synthetic content.
    #[arg(long)]
    pub synthetic_media: bool,
    /// Declare a paid product placement, sponsorship or endorsement.
    #[arg(long)]
    pub paid_promotion: bool,
    /// Do not notify subscribers of the upload.
    #[arg(long)]
    pub no_notify: bool,
    /// Upload a file the ledger says was already posted.
    #[arg(long)]
    pub again: bool,
    /// Check everything and show what would be sent, without the Keychain
    /// or any request.
    #[arg(long)]
    pub dry_run: bool,
    /// Upload without asking.
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct ChannelArgs {
    #[command(subcommand)]
    pub command: Option<ChannelCmd>,
}

#[derive(Subcommand, Debug)]
pub enum ChannelCmd {
    /// The signed-in channel (channel/v1), as `channel` alone shows it.
    /// 1 unit.
    Show,
    /// Change the channel's description, keywords or default language
    /// (channel-update/v1), keeping its other settings. Reads the channel,
    /// asks unless --force (a script without --force is refused before
    /// any request), sends the change, and reads it back to confirm. 50
    /// units, and about 2 to read before and after; 1, and no question,
    /// when nothing would change. The title, the links and the banner are set in
    /// YouTube Studio: the API does not change them.
    Set(ChannelSetArgs),
}

#[derive(Args, Debug)]
pub struct ChannelSetArgs {
    /// The description, at most 1,000 characters.
    #[arg(long, value_name = "TEXT", conflicts_with = "description_file")]
    pub description: Option<String>,
    /// Read the description from a file (UTF-8). Whitespace around it is
    /// dropped.
    #[arg(long, value_name = "PATH")]
    pub description_file: Option<PathBuf>,
    /// A keyword; repeat it or separate keywords with commas. Replaces the
    /// channel's keywords; together at most 500 characters.
    #[arg(long = "keyword", value_name = "KEYWORD")]
    pub keywords: Vec<String>,
    /// Remove every keyword.
    #[arg(long, conflicts_with = "keywords")]
    pub no_keywords: bool,
    /// The language of the channel's title and description (BCP-47, `en`).
    /// An update that names none sets `en`, so a channel without one gets
    /// `en` unless this names another.
    #[arg(long, value_name = "TAG")]
    pub language: Option<String>,
    /// Read the channel and show what would change, without changing it.
    #[arg(long)]
    pub dry_run: bool,
    /// Change it without asking.
    #[arg(long)]
    pub force: bool,
}

#[derive(Subcommand, Debug)]
pub enum AccountsCmd {
    /// The one channel this install signs in as.
    #[command(visible_alias = "ls")]
    List,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// At most this many videos, newest first.
    #[arg(long, value_name = "N", default_value_t = 50)]
    pub limit: usize,
    /// Only videos uploaded on or after this day (YYYY-MM-DD, UTC).
    #[arg(long, value_name = "YYYY-MM-DD")]
    pub since: Option<String>,
    /// Only videos uploaded on or before this day (YYYY-MM-DD, UTC).
    #[arg(long, value_name = "YYYY-MM-DD")]
    pub until: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum CommentsCmd {
    /// A video's comments, newest thread first, each with every reply
    /// (comment-list/v1). About 1 unit per 100 threads.
    #[command(visible_alias = "ls")]
    List(CommentsListArgs),
    /// Comments on the channel's videos waiting for an answer: by someone
    /// else, with no reply of ours after them (comment-unanswered/v1). Each
    /// line gives the video and comment ids `comments reply` takes. Also
    /// counts the comments YouTube holds for review. About 2 units per 100
    /// threads.
    Unanswered,
    /// Reply to a comment on one of the channel's videos, as the channel:
    /// `reply <POST_ID> <COMMENT_ID> <TEXT>`, or `reply <COMMENT_ID> <TEXT>
    /// --post <POST_ID>`. Asks first unless --force. 50 units, and about 5
    /// to check and read back.
    Reply(ReplyArgs),
}

#[derive(Args, Debug)]
pub struct CommentsListArgs {
    /// The video's id.
    pub post_id: String,
    /// List the comments YouTube holds for review instead (approve or
    /// remove them in YouTube Studio).
    #[arg(long)]
    pub held: bool,
    /// At most this many threads.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,
}

#[derive(Args, Debug)]
pub struct ReplyArgs {
    /// `<POST_ID> <COMMENT_ID> <TEXT>`, or `<COMMENT_ID> <TEXT>` with
    /// --post.
    #[arg(num_args = 2..=3, value_name = "ARGS", required = true)]
    pub args: Vec<String>,
    /// The video the comment is on (with two arguments).
    #[arg(long, value_name = "POST_ID")]
    pub post: Option<String>,
    /// Show what would be sent, without sending it. Still reads the thread,
    /// to check the comment and look for the same reply.
    #[arg(long)]
    pub dry_run: bool,
    /// Reply without asking.
    #[arg(long)]
    pub force: bool,
    /// Refused (exit 2): YouTube's API has no way to like a comment. Taken
    /// so a caller written for social/v1 gets a clear answer.
    #[arg(long)]
    pub like: bool,
}

impl ReplyArgs {
    /// The video, the comment and the text, from either form.
    pub fn parts(&self) -> Result<(&str, &str, &str), pk_cli_core::CliError> {
        use pk_cli_core::CliError;
        if self.like {
            return Err(CliError::Usage(
                "--like: YouTube's API cannot like a comment; like it in YouTube Studio".into(),
            ));
        }
        match self.args.as_slice() {
            [post, comment, text] => {
                if self.post.as_deref().is_some_and(|p| p != post) {
                    return Err(CliError::Usage(format!(
                        "--post {} and the first argument {post} name different videos",
                        self.post.as_deref().unwrap_or_default()
                    )));
                }
                Ok((post, comment, text))
            }
            [comment, text] => {
                let post = self.post.as_deref().ok_or_else(|| {
                    CliError::Usage(
                        "name the video: `youtube --profile <NAME> comments reply <POST_ID> <COMMENT_ID> <TEXT>`, or \
                         --post <POST_ID>"
                            .into(),
                    )
                })?;
                Ok((post, comment, text))
            }
            _ => Err(CliError::Usage(
                "comments reply takes <POST_ID> <COMMENT_ID> <TEXT>".into(),
            )),
        }
    }
}

#[derive(Args, Debug)]
pub struct CategoriesArgs {
    /// The region (ISO 3166-1 alpha-2).
    #[arg(long, value_name = "CC", default_value = "US")]
    pub region: String,
    /// The language of the names.
    #[arg(long, value_name = "TAG", default_value = "en")]
    pub language: String,
}

#[derive(Args, Debug)]
pub struct ApiArgs {
    /// GET, POST, PUT or DELETE.
    pub method: String,
    /// A path under https://www.googleapis.com/youtube/v3
    /// (`channels?part=snippet&mine=true`).
    pub path: String,
    /// A JSON request body.
    #[arg(long, value_name = "JSON")]
    pub data: Option<String>,
    /// Send a write without asking.
    #[arg(long)]
    pub force: bool,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Print the config file path.
    Path,
    /// Show the effective configuration.
    Show,
    /// Set a key: client_id; made_for_kids, category_id, default_language
    /// and time_zone, the defaults for new posts; api_base, upload_base,
    /// token_url, authorize_url and revoke_url, which accept only Google's
    /// own https hosts or this machine (a test server).
    Set { key: String, value: String },
    /// Remove a key.
    Unset { key: String },
}

#[derive(Subcommand, Debug)]
pub enum PlaylistsCmd {
    /// List playlists owned by the signed-in channel.
    #[command(visible_alias = "ls")]
    List {
        /// At most this many playlists. Omit to read all pages.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Create a private playlist, or reuse an exact private match.
    CreatePrivate {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        description: String,
        #[command(flatten)]
        write: PlaylistWrite,
    },
    /// Add an owned video to an owned private playlist, unless already present.
    Add {
        playlist: String,
        video: String,
        #[command(flatten)]
        write: PlaylistWrite,
    },
}

#[derive(Args, Debug)]
pub struct PlaylistWrite {
    /// Preview without writing.
    #[arg(long)]
    pub dry_run: bool,
    /// Apply without asking for confirmation.
    #[arg(long)]
    pub force: bool,
}
