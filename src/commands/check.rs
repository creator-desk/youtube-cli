//! Local setup evidence only. Never refresh a sign-in or contact a provider.
use super::Ctx;
use pk_cli_core::{output, CliError};
use serde_json::{json, Value};

pub fn run(ctx: &Ctx) -> Result<(), CliError> {
    let cfg = ctx.config()?;
    let profile = ctx.unchanged(&cfg)?;
    let channel = cfg.channel_of(&profile.name)?;
    let mut steps = vec![
        (
            "client",
            Some(cfg.client_id.is_some()),
            "Configure the desktop client with auth set-client",
        ),
        (
            "channel",
            Some(channel.is_some()),
            "Add the account as a tester if required, then run auth login",
        ),
    ];
    for scope in crate::google::SCOPES {
        steps.push((
            scope.name,
            channel
                .as_ref()
                .map(|c| c.scopes.iter().any(|s| s == scope.name)),
            "Grant the missing scope with auth login",
        ));
    }
    let doc = document(&steps);
    output::emit(ctx.json(), "setup-check", doc, |v| {
        for step in v["steps"].as_array().into_iter().flatten() {
            let state = match step["done"].as_bool() {
                Some(true) => "done",
                Some(false) => "missing",
                None => "unknown",
            };
            println!("{state}  {}", step["id"].as_str().unwrap_or_default());
        }
        if let Some(next) = v["next"].as_str() {
            println!("Next: {next}");
        }
    });
    Ok(())
}

fn document(steps: &[(&str, Option<bool>, &str)]) -> Value {
    let steps: Vec<_> = steps
        .iter()
        .map(|(id, done, action)| json!({"id":id,"done":done,"action":action}))
        .collect();
    let next = steps
        .iter()
        .find(|step| step["done"] != true)
        .map(|step| &step["action"]);
    json!({"schema":"setup-check/v1","platform":"youtube","steps":steps,"next":next})
}

#[test]
fn first_unverified_step_is_next() {
    let doc = document(&[
        ("app", Some(true), "configure"),
        ("tester", None, "check invitation"),
        ("login", Some(false), "sign in"),
    ]);
    assert_eq!(doc["next"], "check invitation");
    assert!(doc["steps"][1]["done"].is_null());
    assert!(document(&[("app", Some(true), "configure")])["next"].is_null());
}
