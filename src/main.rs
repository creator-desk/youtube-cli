use clap::{CommandFactory, Parser};
use pk_cli_core::info::{AuthInfo, CliInfo};
use pk_cli_core::{output, CliError};
use pk_cli_selfupdate::Updater;

use youtube::cli::{AccountsCmd, AuthCmd, Cli, Command};
use youtube::commands::{self, transport, Ctx, BIN, REPO};

fn main() {
    let cli = Cli::parse();
    if let Err(e) = run(&cli) {
        std::process::exit(output::fail(&e, cli.common.json));
    }
}

fn run(cli: &Cli) -> Result<(), CliError> {
    // Commands that need no config, vault or network.
    match &cli.command {
        Command::Completions { shell } => {
            clap_complete::generate(*shell, &mut Cli::command(), BIN, &mut std::io::stdout());
            return Ok(());
        }
        Command::Info => {
            let info = CliInfo::new(
                BIN,
                env!("CARGO_PKG_VERSION"),
                &format!("https://github.com/{REPO}"),
                AuthInfo {
                    required: true,
                    method: "browser-session".into(),
                    login_hint: Some(format!("{BIN} --profile <NAME> auth login")),
                },
                &[
                    "auth",
                    "profiles",
                    "channel",
                    "studio",
                    "accounts",
                    "posts",
                    "playlists",
                    "comments",
                    "categories",
                    "quota",
                    "api",
                    "config",
                ],
            )
            .with_profiles(&[pk_cli_social::PROFILE])
            .with_build(pk_cli_core::build_info!());
            output::json(&commands::to_json(&info)?);
            return Ok(());
        }
        Command::SelfUpdate(args) => {
            return Updater {
                repo: REPO.into(),
                binary: BIN.into(),
                target: env!("BUILD_TARGET").into(),
                current: env!("CARGO_PKG_VERSION").into(),
            }
            .run(args, cli.common.json, cli.common.quiet);
        }
        Command::Quota => return commands::quota::run(cli.common.json),
        _ => {}
    }
    let mut ctx = Ctx::for_binary(cli.common.clone(), cli.config.clone())?;
    // Commands that touch no channel: profiles, the shared OAuth client and
    // the shared settings.
    match &cli.command {
        Command::Profiles(cmd) => {
            let note = |m: &str| eprintln!("{m}");
            let host = commands::profiles::Host {
                store: &ctx.store,
                vault: ctx.vault.as_ref(),
                lock: &ctx.lock,
                note: &note,
            };
            return commands::profiles::run(cmd, &host, &cli.common);
        }
        Command::Auth(cmd @ AuthCmd::SetClient(_)) => return commands::auth::run(&ctx, cmd),
        Command::Config(cmd) => return commands::config::run(&ctx, cmd),
        _ => {}
    }
    // Every other command acts on one channel: `--profile` first, before
    // the Keychain or the network.
    ctx.require(&cli.profile)?;
    match &cli.command {
        Command::Auth(cmd) => commands::auth::run(&ctx, cmd),
        Command::Channel(a) => commands::channel::run(&ctx, a, &transport()?),
        Command::Accounts(AccountsCmd::List) => commands::channel::accounts(&ctx, &transport()?),
        Command::Playlists(cmd) => commands::playlists::run(&ctx, cmd, &transport()?),
        Command::Studio(cmd) => commands::studio::run(&ctx, cmd, &transport()?),
        Command::SetupCheck => commands::check::run(&ctx),
        Command::Posts(cmd) => commands::posts::run(&ctx, cmd),
        Command::Comments(cmd) => commands::comments::run(&ctx, cmd),
        Command::Categories(a) => commands::channel::categories(&ctx, a, &transport()?),
        Command::Api(a) => commands::api::run(&ctx, a, &transport()?),
        Command::Config(_)
        | Command::Profiles(_)
        | Command::SelfUpdate(_)
        | Command::Completions { .. }
        | Command::Info
        | Command::Quota => Ok(()),
    }
}
