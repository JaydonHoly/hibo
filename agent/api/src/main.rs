//! `agent-host`：启动语言中立的本地 Agent Host。

use agent_api::{Host, HostOptions};
use agent_config::resolve_home;
use std::path::PathBuf;

#[tokio::main]
async fn main() {
    if let Err(message) = run().await {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let options = parse_args()?;
    let home = resolve_home(Some(options.home)).map_err(|error| error.to_string())?;
    let logging = agent_log::init(&home.path);
    for warning in &logging.warnings {
        eprintln!("warning: {warning}");
    }
    let workspace = match options.workspace {
        Some(workspace) => workspace,
        None => std::env::current_dir().map_err(|error| error.to_string())?,
    };
    let host = Host::bind(HostOptions {
        home: home.path.clone(),
        workspace,
    })
    .await?;
    eprintln!(
        "agent-host listening on 127.0.0.1:{} (home {}, discovery {})",
        host.port,
        host.home.display(),
        host.api_file.display()
    );
    host.serve().await
}

struct Options {
    home: PathBuf,
    workspace: Option<PathBuf>,
}

fn parse_args() -> Result<Options, String> {
    let mut args = std::env::args().skip(1);
    let mut home = None;
    let mut workspace = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--home" => {
                home = Some(PathBuf::from(
                    args.next().ok_or("--home needs a value")?,
                ))
            }
            "--workspace" => {
                workspace = Some(PathBuf::from(
                    args.next().ok_or("--workspace needs a value")?,
                ))
            }
            "-h" | "--help" => {
                println!("agent-host [--home <dir>] [--workspace <dir>]");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let home = match home {
        Some(home) => home,
        None => resolve_home(None)
            .map_err(|error| error.to_string())?
            .path,
    };
    Ok(Options { home, workspace })
}
