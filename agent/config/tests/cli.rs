//! `agent-config` 的端到端行为：首启、错误可见性、密钥不进入输出。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BIN: &str = env!("CARGO_BIN_EXE_agent-config");
const SECRET: &str = "sk-SECRET-0123456789";

fn home(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("agent-config-cli-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    path
}

fn run(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(BIN);
    command
        .arg("--home")
        .arg(home)
        .args(args)
        .env_remove("HIBO_HOME")
        .env_remove("HIBO_LOG");
    command.output().expect("run agent-config")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn valid_config(secret: &str) -> String {
    format!(
        r#"version = 1

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = "{secret}"
"#
    )
}

fn broken_config() -> String {
    format!(
        r#"version = 1

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = {SECRET}
"#
    )
}

#[test]
fn first_run_creates_the_template() {
    let dir = home("first");
    let output = run(&dir, &["validate"]);

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).starts_with("ok: "));
    assert!(dir.join("config.toml").exists());
}

#[test]
fn broken_config_prints_an_error_without_the_key() {
    let dir = home("broken");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.toml"), broken_config()).unwrap();

    let output = run(&dir, &["validate"]);

    assert!(!output.status.success());
    let error = stderr(&output);
    assert!(error.contains("CONFIG_PARSE"), "{error}");
    assert!(!error.contains(SECRET), "{error}");

    let log = fs::read_to_string(dir.join("logs/agent.log")).unwrap_or_default();
    assert!(!log.contains(SECRET), "{log}");
}

#[test]
fn fatal_error_is_visible_when_the_log_filter_is_off() {
    let dir = home("silent");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.toml"), broken_config()).unwrap();

    let mut command = Command::new(BIN);
    command
        .arg("--home")
        .arg(&dir)
        .arg("validate")
        .env_remove("HIBO_HOME")
        .env("HIBO_LOG", "off");
    let output = command.output().expect("run agent-config");

    assert!(!output.status.success());
    let error = stderr(&output);
    assert!(
        error.contains("CONFIG_PARSE"),
        "stderr was empty: {error:?}"
    );
    assert!(!error.contains(SECRET), "{error}");
}

#[test]
fn show_never_prints_the_api_key() {
    let dir = home("show");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("config.toml"), valid_config(SECRET)).unwrap();

    let output = run(&dir, &["show"]);

    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("api_key set"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
    assert!(text.contains("batch_budget_s 600"), "{text}");
    assert!(
        text.contains("model:   m -> openai-compatible/m via https://example.com"),
        "{text}"
    );
    assert!(text.contains("warnings:"), "{text}");

    let log = fs::read_to_string(dir.join("logs/agent.log")).unwrap_or_default();
    assert!(!log.contains(SECRET), "{log}");
}

#[test]
fn hip_home_is_used_without_the_flag() {
    let dir = home("env");
    let output = Command::new(BIN)
        .arg("validate")
        .env("HIBO_HOME", &dir)
        .env_remove("HIBO_LOG")
        .output()
        .expect("run agent-config");

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(dir.join("config.toml").exists());
}

#[test]
fn the_flag_beats_hip_home() {
    let env_home = home("env-flag");
    let flag_home = home("flag");
    let output = Command::new(BIN)
        .arg("--home")
        .arg(&flag_home)
        .arg("validate")
        .env("HIBO_HOME", &env_home)
        .env_remove("HIBO_LOG")
        .output()
        .expect("run agent-config");

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(flag_home.join("config.toml").exists());
    assert!(!env_home.join("config.toml").exists());
}

#[cfg(unix)]
#[test]
fn first_run_creates_a_private_home() {
    use std::os::unix::fs::PermissionsExt;

    let dir = home("private-home");
    let output = run(&dir, &["validate"]);

    assert!(output.status.success(), "{}", stderr(&output));
    let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
}
