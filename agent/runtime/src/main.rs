//! 配置命令行：校验当前配置，或打印实际生效的配置。
//!
//! 配置错误总是写到 stderr。日志不可用或过滤关闭时，错误仍然可见。

use agent_runtime::config::{
    prepare_home, resolve_home, Config, ConfigError, Home, Loaded, CONFIG_FILE,
};
use std::path::PathBuf;

fn main() {
    if let Err(message) = run() {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}

#[derive(Clone, Copy)]
enum Command {
    Show,
    Validate,
}

struct Options {
    home: Option<PathBuf>,
    command: Command,
}

fn run() -> Result<(), String> {
    let options = parse_args()?;
    let home = resolve_home(options.home).map_err(|error| error.to_string())?;
    // 先建 home，保证首次启动时目录权限由配置层决定，而不是由日志层默认创建。
    prepare_home(&home.path).map_err(|error| error.to_string())?;
    let logging = agent_log::init(&home.path);
    for warning in &logging.warnings {
        eprintln!("warning: {warning}");
    }

    tracing::info!(
        event = "config.home",
        home = %home.path.display(),
        source = home.source.label()
    );

    let loaded = match Config::load(&home.path) {
        Ok(loaded) => loaded,
        Err(error) => {
            log_error(&error, &home);
            return Err(error.to_string());
        }
    };
    log_loaded(&loaded, &home);

    match options.command {
        Command::Validate => print_validate(&loaded),
        Command::Show => print_show(&home, &loaded, &logging.file),
    }
    Ok(())
}

fn parse_args() -> Result<Options, String> {
    let mut home = None;
    let mut command = Command::Show;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--home" => home = Some(PathBuf::from(args.next().ok_or("--home needs a value")?)),
            "-h" | "--help" => {
                print_help();
                std::process::exit(0);
            }
            "show" => command = Command::Show,
            "validate" => command = Command::Validate,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Options { home, command })
}

fn print_help() {
    println!(
        "agent-config [--home <dir>] [show|validate]\n\
         \n\
         show      print the effective configuration (default)\n\
         validate  check the configuration and exit\n\
         \n\
         api_key values are never printed."
    );
}

fn log_error(error: &ConfigError, home: &Home) {
    tracing::error!(
        event = "config.error",
        code = error.code(),
        field = error.field().unwrap_or(""),
        fix = error.fix().unwrap_or(""),
        path = %home.path.join(CONFIG_FILE).display(),
        message = error.message()
    );
}

fn log_loaded(loaded: &Loaded, home: &Home) {
    let config = &loaded.config;
    tracing::info!(
        event = "config.loaded",
        path = %config.path().display(),
        home = %home.path.display(),
        model = %config.agent.model,
        created = loaded.created
    );
    if loaded.created {
        tracing::info!(event = "config.created", path = %config.path().display());
    }
    for change in config.normalized() {
        tracing::info!(
            event = "config.normalized",
            field = %change.field,
            change = change.change
        );
    }
    for warning in &loaded.warnings {
        tracing::warn!(
            event = "config.warning",
            code = warning.code,
            message = %warning.message,
            fix = warning.fix.as_deref().unwrap_or("")
        );
    }
}

fn print_validate(loaded: &Loaded) {
    println!("ok: {}", loaded.config.path().display());
}

fn print_show(home: &Home, loaded: &Loaded, log: &Option<PathBuf>) {
    let config = &loaded.config;
    println!("home:    {} ({})", home.path.display(), home.source.label());
    println!("config:  {}", config.path().display());
    if let Some(path) = log {
        println!("log:     {}", path.display());
    }
    println!("data:    {}", config.data_root().display());
    println!("version: {}", config.version);
    println!(
        "prompt:  {}",
        if config.system_prompt().is_some() {
            "custom"
        } else {
            "built-in"
        }
    );
    for (name, model) in &config.model {
        let selected = if *name == config.agent.model {
            ", selected"
        } else {
            ""
        };
        let key = if model.api_key.is_some() {
            "set"
        } else {
            "missing"
        };
        println!(
            "model:   {name} -> {}/{} via {} (api_key {key}, timeout {}s, total {}s, max body {} bytes{selected})",
            model.provider,
            model.model,
            model.base_url,
            model.timeout_s,
            model.call_total_timeout_s,
            model.max_request_body_bytes
        );
        println!(
            "         reasoning {}, thinking {}, max tokens {}, context window {}, input {}",
            if model.reasoning { "on" } else { "off" },
            model.thinking.as_deref().unwrap_or("provider default"),
            model
                .max_tokens
                .map(|value| value.to_string())
                .unwrap_or_else(|| "provider default".to_owned()),
            model.context_window,
            model.input.join(",")
        );
    }
    println!(
        "limits:  parallel {}, heavy {}, in_flight {}, call_timeout_s {}, batch_budget_s {}",
        config.limits.parallel,
        config.limits.heavy,
        config.limits.in_flight,
        config.limits.call_timeout_s,
        config.limits.batch_budget_s
    );
    println!(
        "context: keep_recent_tokens {}, session_keep_turns {}, memory_top_k {}, soft_percent {}, \
         summary_max_tokens {}, memory_max_tokens {}, skill_catalog_max_tokens {}, \
         active_skills_max_tokens {}, session_history_max_tokens {}",
        config.context.keep_recent_tokens,
        config.context.session_keep_turns,
        config.context.memory_top_k,
        config.context.soft_percent,
        config.context.summary_max_tokens,
        config.context.memory_max_tokens,
        config.context.skill_catalog_max_tokens,
        config.context.active_skills_max_tokens,
        config.context.session_history_max_tokens
    );
    println!(
        "skills:  roots {}, trust_project {}, disabled {}, max_active {}",
        config.skills.roots.len(),
        config.skills.trust_project,
        config.skills.disabled.len(),
        config.skills.max_active
    );
    println!("normalized: {}", config.normalized().len());
    for change in config.normalized() {
        println!("  {}: {}", change.field, change.change);
    }
    println!("warnings: {}", loaded.warnings.len());
    for warning in &loaded.warnings {
        println!("  {}: {}", warning.code, warning.message);
    }
}
