//! 用配置里的模型跑完一个 turn，打印最终回答。
//! 运行：cargo run -p agent-runtime --example live_turn -- --home <dir> [--thinking high] [--attach file] "你好"

use agent_core::{ContentPart, EndReason, Store, TurnCtx};
use agent_runtime::config::{prepare_home, resolve_home, Config};
use agent_runtime::Runtime;
use agent_runtime::{build_media, build_media_caps, build_memory, build_skills, build_tools_with};
use agent_store::JsonlStore;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (home, thinking, attachments, prompt) = parse_args()?;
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

    let model = agent_runtime::build_model(&config)?;
    let store = Arc::new(JsonlStore::open(config.data_root())?);
    let memory = build_memory(&config)?;
    let skills =
        build_skills(&config, &workspace).map_err(|message| format!("skills: {message}"))?;
    let tools = build_tools_with(
        &config,
        store.clone(),
        Some(memory.clone()),
        Some(skills.clone()),
    )?;
    let media = build_media(&config)?;
    let caps = build_media_caps(&config);
    let mut parts: Vec<ContentPart> = Vec::new();
    for path in &attachments {
        let part = media
            .ingest_file(path, None, &caps)
            .map_err(|error| format!("attachment {}: {error}", path.display()))?;
        parts.push(part);
    }
    let id = format!(
        "live-{}-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        std::process::id()
    );
    store
        .seed_parts(&id, &id, &prompt, &parts)
        .map_err(|error| format!("seed: {error}"))?;

    let runtime = Runtime::new(
        store.clone(),
        Arc::new(model),
        tools.toolbox.clone(),
        config.limits(),
        config.call_timeout(),
    )
    .with_memory(memory)
    .with_skills(skills);
    let ctx = TurnCtx {
        turn: id.clone(),
        session: id.clone(),
        owner: "live".to_owned(),
        cancel: CancellationToken::new(),
        budget: config.batch_budget(),
        call_timeout: config.call_timeout(),
        max_steps: config.max_steps(),
        workspace,
        thinking,
        context: config.context_limits(),
        system_prompt: config.system_prompt_or_default().to_owned(),
        system_tokens: agent_runtime::system_tokens(&config),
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
        (Some(text), Some(EndReason::ContextExhausted)) => {
            println!("{text}\n\n[stopped because the context was exhausted]")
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

fn parse_args() -> Result<(Option<PathBuf>, Option<String>, Vec<PathBuf>, String), String> {
    let mut home = None;
    let mut thinking = None;
    let mut attachments = Vec::new();
    let mut prompt = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--home" {
            home = Some(PathBuf::from(args.next().ok_or("--home needs a value")?));
        } else if arg == "--thinking" {
            thinking = Some(args.next().ok_or("--thinking needs a value")?);
        } else if arg == "--attach" {
            attachments.push(PathBuf::from(args.next().ok_or("--attach needs a path")?));
        } else {
            prompt.push(arg);
        }
    }
    let prompt = prompt.join(" ");
    if prompt.trim().is_empty() {
        return Err(
            "usage: live_turn [--home <dir>] [--thinking <level>] [--attach <path>]... <prompt>"
                .to_owned(),
        );
    }
    Ok((home, thinking, attachments, prompt))
}
