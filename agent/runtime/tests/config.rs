use agent_runtime::config::{Config, ConfigError, CONFIG_FILE, EXAMPLE, MAX_CONFIG_BYTES};
use std::fs;
use std::path::PathBuf;

fn home(tag: &str) -> PathBuf {
    let path =
        std::env::temp_dir().join(format!("agent-runtime-config-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    path
}

fn parse(text: &str, tag: &str) -> Result<Config, ConfigError> {
    Config::parse(text, home(tag))
}

fn minimal(tag: &str) -> Config {
    parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        tag,
    )
    .unwrap()
}

#[test]
fn example_template_is_valid() {
    let config = parse(EXAMPLE, "example").unwrap();
    assert_eq!(config.version, 1);
    assert_eq!(config.agent.name, "default");
    assert_eq!(config.agent.model, "deepseek");
    assert_eq!(config.limits.parallel, 32);
    assert_eq!(config.limits.in_flight, 512);
    assert_eq!(config.warnings().len(), 1);
    assert!(config
        .normalized()
        .iter()
        .any(|change| change.field.ends_with("api_key")));
}

#[test]
fn first_run_writes_template() {
    let dir = home("first");
    let loaded = Config::load(&dir).unwrap();

    assert!(loaded.created);
    assert!(dir.join(CONFIG_FILE).exists());
    assert_eq!(loaded.config.data_root(), dir.join("data"));
    assert_eq!(loaded.config.call_timeout().as_secs(), 120);

    let again = Config::load(&dir).unwrap();
    assert!(!again.created);
}

#[test]
fn relative_storage_root_resolves_against_home() {
    let dir = home("storage");
    let config = parse(
        r#"
[storage]
root = "store"

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "storage",
    )
    .unwrap();
    assert_eq!(config.data_root(), dir.join("store"));
}

#[test]
fn unknown_fields_are_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[limits]
paralel = 4
"#,
        "unknown",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_PARSE");
    assert!(error.message().contains("paralel"), "{error}");
}

#[test]
fn missing_model_reference_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "missing"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "missing",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("agent.model"));
    assert!(error.message().contains("missing"), "{error}");
}

#[test]
fn empty_file_is_rejected() {
    let dir = home("empty");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(CONFIG_FILE), "").unwrap();
    let error = Config::load(&dir).unwrap_err();
    assert_eq!(error.code(), "CONFIG_EMPTY");
}

#[test]
fn bom_is_ignored() {
    let text = format!("\u{feff}{EXAMPLE}");
    assert!(parse(&text, "bom").is_ok());
}

#[test]
fn key_and_url_are_normalized() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = " https://example.com/v1/ "
model = " m "
api_key = " sk-x "
"#,
        "normalize",
    )
    .unwrap();

    let model = &config.model["m"];
    assert_eq!(model.base_url, "https://example.com/v1");
    assert_eq!(model.model, "m");
    assert_eq!(model.api_key.as_deref(), Some("sk-x"));
    assert!(config
        .normalized()
        .iter()
        .any(|change| change.change == "trailing slash removed"));
}

#[test]
fn base_url_without_host_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://"
model = "m"
"#,
        "no-host",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("model.m.base_url"));
}

#[test]
fn newer_version_is_rejected() {
    let error = parse(
        r#"
version = 2

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "version",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_VERSION");
}

#[test]
fn model_names_differing_by_case_are_rejected() {
    let error = parse(
        r#"
[agent]
model = "M"

[model.M]
base_url = "https://example.com"
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "case",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("model"));
}

#[test]
fn empty_storage_root_is_rejected() {
    let error = parse(
        r#"
[storage]
root = ""

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "root",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("storage.root"));
}

#[test]
fn limits_are_capped() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[limits]
parallel = 5000
in_flight = 6000
"#,
        "cap",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_LIMIT");
}

#[test]
fn debug_output_hides_api_key() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = "sk-secret"
"#,
        "debug",
    )
    .unwrap();
    let text = format!("{config:?}");
    assert!(!text.contains("sk-secret"), "{text}");
    assert!(text.contains("***"), "{text}");
}

#[test]
fn config_path_that_is_a_directory_is_rejected() {
    let dir = home("path");
    fs::create_dir_all(dir.join(CONFIG_FILE)).unwrap();
    let error = Config::load(&dir).unwrap_err();
    assert_eq!(error.code(), "CONFIG_PATH");
}

#[test]
fn oversized_file_is_rejected() {
    let dir = home("size");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(CONFIG_FILE),
        vec![b'x'; MAX_CONFIG_BYTES as usize + 1],
    )
    .unwrap();
    let error = Config::load(&dir).unwrap_err();
    assert_eq!(error.code(), "CONFIG_SIZE");
}

#[test]
fn remote_model_without_key_warns() {
    let config = minimal("warn");
    let warnings = config.warnings();
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].code, "CONFIG_EMPTY_API_KEY");
    assert!(warnings[0].fix.is_some());
}

#[test]
fn local_model_without_key_does_not_warn() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "http://localhost:11434/v1"
model = "llama"
"#,
        "local",
    )
    .unwrap();
    assert!(config.warnings().is_empty());
}

#[test]
fn moved_data_root_warns() {
    let dir = home("moved");
    fs::create_dir_all(dir.join("data")).unwrap();
    fs::write(
        dir.join(CONFIG_FILE),
        r#"
[storage]
root = "store"

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
    )
    .unwrap();
    let loaded = Config::load(&dir).unwrap();
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.code == "CONFIG_DATA_MOVED"));
}

#[cfg(unix)]
#[test]
fn world_readable_config_warns() {
    use std::os::unix::fs::PermissionsExt;

    let dir = home("mode");
    Config::load(&dir).unwrap();
    fs::set_permissions(dir.join(CONFIG_FILE), fs::Permissions::from_mode(0o644)).unwrap();
    let loaded = Config::load(&dir).unwrap();
    assert!(loaded
        .warnings
        .iter()
        .any(|warning| warning.code == "CONFIG_PERMISSIONS"));
}
