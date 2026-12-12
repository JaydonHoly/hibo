//! 配置命令行：校验当前配置，或打印实际生效的配置。

use agent_runtime::config::{resolve_home, Config, ConfigError, Home, Loaded, CONFIG_FILE};
use std::path::PathBuf;

fn main() {
    match run() {
        Ok(()) => {}
        Err(Failure::Logged) => std::process::exit(1),
        Err(Failure::Plain(message)) => {
            eprintln!("error: {message}");
            std::process::exit(1);
        }
    }
}

/// 配置错误已经写入日志和控制台，主函数不再重复打印。
enum Failure {
    Logged,
    Plain(String),
}

impl From<ConfigError> for Failure {
    fn from(error: ConfigError) -> Self {
        Self::Plain(error.to_string())
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Plain(message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self::Plain(message.to_owned())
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

fn run() -> Result<(), Failure> {
    let options = parse_args()?;
    let home = resolve_home(options.home)?;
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
            return Err(Failure::Logged);
        }
    };
    log_loaded(&loaded, &home);

    match options.command {
        Command::Validate => print_validate(&loaded),
        Command::Show => print_show(&home, &loaded, &logging.file),
    }
    Ok(())
}

fn parse_args() -> Result<Options, Failure> {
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
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }
    Ok(Options { home, command })
}

fn print_help() {
    println!(
        "agent-config [--home <dir>] [show|validate]\n\
         \n\
         show      print the effective configuration (default)\n\
         validate  check the configuration and exit"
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
    println!("home:   {} ({})", home.path.display(), home.source.label());
    println!("config: {}", config.path().display());
    if let Some(path) = log {
        println!("log:    {}", path.display());
    }
    println!("data:   {}", config.data_root().display());
    println!(
        "agent:  {} (model {})",
        config.agent.name, config.agent.model
    );
    println!(
        "limits: parallel {}, heavy {}, in_flight {}",
        config.limits.parallel, config.limits.heavy, config.limits.in_flight
    );
}
