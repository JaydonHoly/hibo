//! 用配置里的模型跑完一个 turn，打印最终回答。
//! 运行：cargo run -p agent-runtime --example live_turn -- --home <dir> [--thinking high] "你好"

use agent_core::{EndReason, Store, TurnCtx};
use agent_runtime::config::{prepare_home, resolve_home, Config};
use agent_runtime::Runtime;
use agent_store::JsonlStore;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (home, thinking, prompt) = parse_args()?;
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
    eprintln!(
        "home:  {}\nmodel: {} -> {} via {}",
        home.path.display(),
        config.agent.model,
        config.model().model,
        config.model().base_url
    );

    let model = agent_runtime::build_model(&config)?;
    let store = Arc::new(JsonlStore::open(config.data_root())?);
    let tools = agent_tools::standard(&config.data_root())?;
    let id = format!(
        "live-{}-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        std::process::id()
    );
    store
        .seed(&id, &id, &prompt)
        .map_err(|error| format!("seed: {error}"))?;

    let runtime = Runtime::new(
        store.clone(),
        Arc::new(model),
        tools.toolbox.clone(),
        config.limits(),
        config.call_timeout(),
    );
    let ctx = TurnCtx {
        turn: id.clone(),
        session: id.clone(),
        owner: "live".to_owned(),
        cancel: CancellationToken::new(),
        budget: config.batch_budget(),
        call_timeout: config.call_timeout(),
        max_steps: config.max_steps(),
        workspace: std::env::current_dir()?,
        thinking,
    };

    let result = runtime.run_turn(&ctx).await;
    tools.shutdown().await;
    if let Err(error) = result {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
    let state = store
        .load(&id)
        .await
        .map_err(|error| format!("load: {error}"))?;
    match (state.final_text.as_deref(), state.end) {
        (Some(text), Some(EndReason::Truncated)) => {
            println!("{text}\n\n[truncated by the output limit]")
        }
        (Some(text), Some(EndReason::StepLimit)) => {
            println!("{text}\n\n[stopped by the step limit]")
        }
        (Some(text), _) => println!("{text}"),
        (None, Some(end)) => eprintln!(
            "no final answer; the turn ended with {end:?} at step {}",
            state.step
        ),
        (None, None) => eprintln!(
            "no final answer; the turn is resumable at step {}",
            state.step
        ),
    }
    Ok(())
}

fn parse_args() -> Result<(Option<PathBuf>, Option<String>, String), String> {
    let mut home = None;
    let mut thinking = None;
    let mut prompt = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--home" {
            home = Some(PathBuf::from(args.next().ok_or("--home needs a value")?));
        } else if arg == "--thinking" {
            thinking = Some(args.next().ok_or("--thinking needs a value")?);
        } else {
            prompt.push(arg);
        }
    }
    let prompt = prompt.join(" ");
    if prompt.trim().is_empty() {
        return Err("usage: live_turn [--home <dir>] [--thinking <level>] <prompt>".to_owned());
    }
    Ok((home, thinking, prompt))
}
