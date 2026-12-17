//! Local setup evidence only. Never refresh a sign-in or contact a provider.
use super::Ctx;
use pk_cli_core::{output, CliError};
use serde::Serialize;

pub fn run(ctx: &Ctx) -> Result<(), CliError> {
    let cfg = ctx.config()?;
    let profile = ctx.unchanged(&cfg)?;
    let channel = cfg.channel_of(&profile.name)?;
    let mut steps = vec![
        Step::new(
            "client",
            Some(cfg.client_id.is_some()),
            "Configure the desktop client with auth set-client",
        ),
        Step::new(
            "channel",
            Some(channel.is_some()),
            "Add the account as a tester if required, then run auth login",
        ),
    ];
    for scope in crate::google::SCOPES {
        steps.push(Step::new(
            scope.name,
            channel
                .as_ref()
                .map(|c| c.scopes.iter().any(|s| s == scope.name)),
            "Grant the missing scope with auth login",
        ));
    }
    emit(ctx, Report { steps })
}

#[derive(Serialize)]
struct Step {
    id: &'static str,
    done: Option<bool>,
    action: &'static str,
    optional: bool,
}

impl Step {
    fn new(id: &'static str, done: Option<bool>, action: &'static str) -> Self {
        Self {
            id,
            done,
            action,
            optional: false,
        }
    }
}

struct Report {
    steps: Vec<Step>,
}

impl Report {
    fn next(&self) -> Option<&Step> {
        self.steps
            .iter()
            .find(|s| !s.optional && s.done != Some(true))
    }
    fn document(&self) -> serde_json::Value {
        let next = self.next();
        serde_json::json!({"platform":"youtube","steps":self.steps,"next":next.map(|s|s.action),"next_id":next.map(|s|s.id)})
    }
}

fn emit(ctx: &Ctx, report: Report) -> Result<(), CliError> {
    output::emit(ctx.json(), "setup-check", report.document(), |_| {
        for step in &report.steps {
            let state = match step.done {
                Some(true) => "done",
                Some(false) => "missing",
                None => "unknown",
            };
            let note = if step.optional { " (optional)" } else { "" };
            println!("{state}  {}{note}", step.id);
            if step.optional && step.done != Some(true) {
                println!("  {}", step.action);
            }
        }
        if let Some(next) = report.next() {
            println!("Next ({}): {}", next.id, next.action);
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn next_skips_optional_steps() {
        let mut manual = Step::new("manual", None, "check invitation");
        manual.optional = true;
        let mut report = Report {
            steps: vec![manual, Step::new("login", Some(false), "sign in")],
        };
        assert_eq!(report.document()["next_id"], "login");
        report.steps[1].done = Some(true);
        assert!(report.document()["next"].is_null());
    }
}
