//! 用配置里的模型跑完一个 turn，打印最终回答。
//! 运行：cargo run -p agent-config --example live_turn -- --home <dir> [--attach file] "你好"

use agent_config::{prepare_home, resolve_home, Config};
use agent_runtime::{Agent, Delivery, SessionRun, UserInput};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (home, attachments, prompt) = parse_args()?;
    let home = resolve_home(home)?;
    prepare_home(&home.path)?;
    for warning in agent_log::init(&home.path).warnings {
        eprintln!("warning: {warning}");
    }
    let loaded = Config::load(&home.path)?;
    for warning in &loaded.warnings {
        eprintln!("warning: {}: {}", warning.code, warning.message);
    }
    let config = loaded.config;
    let workspace = std::env::current_dir()?;
    eprintln!(
        "home:  {}\nmodel: {} -> {} via {}",
        home.path.display(),
        config.agent.model,
        config.model().model,
        config.model().base_url
    );

    let agent = Agent::open(config.agent_config(&workspace))?;
    let mut attachment_ids = Vec::new();
    for path in &attachments {
        let bytes = std::fs::read(path)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("attachment");
        let record = agent
            .add_attachment(name, None, &bytes)
            .map_err(|error| format!("attachment {}: {error}", path.display()))?;
        attachment_ids.push(record.attachment_id);
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_millis();
    let session = format!("live-{stamp}-{}", std::process::id());
    let client_id = format!("live-{stamp}");
    agent
        .submit_message(
            &session,
            &client_id,
            Delivery::Steer,
            UserInput {
                text: prompt,
                attachment_ids,
            },
        )
        .await
        .map_err(|error| error.to_string())?;
    let run = agent
        .run_session(&session)
        .await
        .map_err(|error| error.to_string())?;
    let snapshot = agent
        .session_snapshot(&session)
        .await
        .map_err(|error| error.to_string())?;
    agent.shutdown().await;
    if let Some(turn) = snapshot.turns.last() {
        match &turn.final_text {
            Some(text) => println!("{text}"),
            None => eprintln!(
                "no final answer; turn {} ended with status {:?} at step {}",
                turn.turn_id, turn.status, turn.steps
            ),
        }
    }
    match run {
        SessionRun::Idle { .. } => Ok(()),
        SessionRun::Blocked { code, message, .. } => {
            Err(format!("blocked ({code}): {message}").into())
        }
    }
}

fn parse_args() -> Result<(Option<PathBuf>, Vec<PathBuf>, String), String> {
    let mut home = None;
    let mut attachments = Vec::new();
    let mut prompt = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--home" {
            home = Some(PathBuf::from(args.next().ok_or("--home needs a value")?));
        } else if arg == "--attach" {
            attachments.push(PathBuf::from(args.next().ok_or("--attach needs a path")?));
        } else {
            prompt.push(arg);
        }
    }
    let prompt = prompt.join(" ");
    if prompt.trim().is_empty() {
        return Err(
            "usage: live_turn [--home <dir>] [--attach <path>]... <prompt>".to_owned(),
        );
    }
    Ok((home, attachments, prompt))
}
