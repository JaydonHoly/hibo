use agent_model::ThinkingFormat;
use agent_runtime::config::{
    resolve_home, Config, ConfigError, CONFIG_FILE, EXAMPLE, MAX_CONFIG_BYTES,
};
use agent_runtime::ToolAccess;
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
    assert_eq!(config.agent.model, "deepseek");
    assert_eq!(config.limits.parallel, 32);
    assert_eq!(config.limits.in_flight, 512);
    assert_eq!(config.batch_budget().as_secs(), 600);
    assert_eq!(config.model().call_total_timeout_s, 300);
    assert_eq!(config.model().max_request_body_bytes, 8 * 1024 * 1024);
    assert!(config.model().reasoning);
    assert_eq!(config.model().thinking.as_deref(), Some("high"));
    assert_eq!(config.model().max_tokens, Some(384_000));
    assert!(config.model().compat.requires_reasoning_content);
    assert_eq!(
        config.model().compat.thinking_format,
        Some(ThinkingFormat::Deepseek)
    );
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
    assert_eq!(loaded.config.batch_budget().as_secs(), 600);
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
fn storage_root_is_trimmed() {
    let dir = home("root-trim");
    let config = Config::parse(
        r#"
[storage]
root = "  store  "

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        &dir,
    )
    .unwrap();
    assert_eq!(config.data_root(), dir.join("store"));
    assert!(config
        .normalized()
        .iter()
        .any(|change| change.field == "storage.root"));
}

#[test]
fn storage_root_that_is_a_file_is_rejected() {
    let dir = home("root-file");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("store"), b"x").unwrap();
    let error = Config::parse(
        r#"
[storage]
root = "store"

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        &dir,
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("storage.root"));
}

#[test]
fn storage_root_with_parent_segment_is_rejected() {
    let error = parse(
        r#"
[storage]
root = "../data"

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "parent",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("storage.root"));
    assert!(error.message().contains(".."), "{error}");
}

#[test]
fn data_root_outside_home_warns() {
    let dir = home("outside");
    let outside = std::env::temp_dir().join(format!(
        "agent-runtime-config-outside-{}-data-root",
        std::process::id()
    ));
    let root = outside.to_string_lossy().replace('\\', "/");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(CONFIG_FILE),
        format!(
            r#"[storage]
root = "{root}"

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#
        ),
    )
    .unwrap();
    let loaded = Config::load(&dir).unwrap();
    assert!(
        loaded
            .warnings
            .iter()
            .any(|warning| warning.code == "CONFIG_DATA_OUTSIDE_HOME"),
        "{:?}",
        loaded.warnings
    );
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
fn invalid_utf8_is_rejected() {
    let dir = home("encoding");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(CONFIG_FILE), [0xff, 0xfe, 0x00]).unwrap();
    let error = Config::load(&dir).unwrap_err();
    assert_eq!(error.code(), "CONFIG_ENCODING");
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
model = "m"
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
fn base_url_with_bad_port_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com:99999/v1"
model = "m"
"#,
        "bad-port",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("model.m.base_url"));
    assert!(error.message().contains("port"), "{error}");
}

#[test]
fn base_url_with_credentials_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://user:pass@example.com/v1"
model = "m"
"#,
        "credentials",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("model.m.base_url"));
    assert!(error.message().contains("credentials"), "{error}");
}

#[test]
fn ipv6_base_url_is_valid_and_local() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "http://[::1]:11434/v1"
model = "llama"
"#,
        "ipv6",
    )
    .unwrap();
    assert!(config.warnings().is_empty(), "{:?}", config.warnings());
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
fn step_limit_has_a_default_and_a_cap() {
    assert_eq!(minimal("steps-default").max_steps(), 128);

    for value in ["0", "10001"] {
        let error = parse(
            &format!(
                r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[limits]
max_steps = {value}
"#
            ),
            "steps-cap",
        )
        .unwrap_err();
        assert_eq!(error.code(), "CONFIG_LIMIT");
        assert_eq!(error.field(), Some("limits.max_steps"));
    }
}

#[test]
fn in_flight_must_cover_the_heavy_class() {
    let error = parse(
        r#"
[limits]
parallel = 8
heavy = 64
in_flight = 10

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "inflight-heavy",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("limits.in_flight"));
    assert!(error.message().contains("heavy"), "{error}");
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
fn parse_error_hides_the_api_key() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = sk-REALSECRET-123456
"#,
        "leak",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_PARSE");
    let text = error.to_string();
    assert!(!text.contains("sk-REALSECRET"), "{text}");
    assert!(!error.message().contains("sk-REALSECRET"), "{text}");
}

#[test]
fn parse_error_hides_a_typed_api_key() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = 1234567890123456
"#,
        "leak-typed",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_PARSE");
    let text = error.to_string();
    assert!(!text.contains("1234567890123456"), "{text}");
}

#[test]
fn parse_error_hides_an_inline_table_api_key() {
    let error = parse(
        r#"
[agent]
model = "m"

[model]
m = { base_url = "https://example.com", model = "m", api_key = 1234567890123456 }
"#,
        "leak-inline",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_PARSE");
    let text = error.to_string();
    assert!(!text.contains("1234567890123456"), "{text}");
}

#[test]
fn parse_error_reports_a_position() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = sk-REALSECRET-123456
"#,
        "position",
    )
    .unwrap_err();
    assert!(error.message().contains("line "), "{}", error.message());
    assert!(error.message().contains("column "), "{}", error.message());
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
fn plaintext_remote_key_warns() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "http://api.example.com/v1"
model = "m"
api_key = "sk-x"
"#,
        "plaintext",
    )
    .unwrap();
    let warnings = config.warnings();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.code == "CONFIG_PLAINTEXT_KEY"),
        "{warnings:?}"
    );
}

#[test]
fn timeout_above_batch_budget_warns() {
    let config = parse(
        r#"
[limits]
call_timeout_s = 600
batch_budget_s = 30

[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = "sk-x"
"#,
        "timeout",
    )
    .unwrap();
    let warnings = config.warnings();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.code == "CONFIG_TIMEOUT_UNREACHABLE"),
        "{warnings:?}"
    );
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

#[test]
fn tilde_paths_expand_and_reject_user_homes() {
    let home = resolve_home(Some(PathBuf::from("~/probe"))).unwrap();
    assert!(home.path.is_absolute());
    assert_eq!(home.path.file_name().unwrap(), "probe");

    let error = resolve_home(Some(PathBuf::from("~other/probe"))).unwrap_err();
    assert_eq!(error.code(), "CONFIG_HOME");
}

#[cfg(unix)]
#[test]
fn world_readable_home_warns() {
    use std::os::unix::fs::PermissionsExt;

    let dir = home("home-mode-warn");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(
        dir.join(CONFIG_FILE),
        r#"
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
        .any(|warning| warning.code == "CONFIG_HOME_PERMISSIONS"));
}

#[cfg(unix)]
#[test]
fn new_home_is_private() {
    use std::os::unix::fs::PermissionsExt;

    let dir = home("home-mode");
    agent_runtime::config::prepare_home(&dir).unwrap();
    let mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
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

#[test]
fn system_prompt_is_optional_and_trimmed() {
    let config = parse(
        r#"
[agent]
model = "m"
system_prompt = "  be brief  "

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "prompt",
    )
    .unwrap();
    assert_eq!(config.system_prompt(), Some("be brief"));
    assert!(config
        .normalized()
        .iter()
        .any(|change| change.field == "agent.system_prompt"));

    let empty = parse(
        r#"
[agent]
model = "m"
system_prompt = "   "

[model.m]
base_url = "https://example.com"
model = "m"
"#,
        "prompt-empty",
    )
    .unwrap();
    assert_eq!(empty.system_prompt(), None);
}

#[test]
fn anthropic_provider_is_accepted() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
provider = "anthropic"
base_url = "https://api.anthropic.com"
model = "claude"
"#,
        "anthropic",
    )
    .unwrap();
    assert_eq!(config.model().provider, "anthropic");
}

#[test]
fn model_call_limits_have_defaults() {
    let config = minimal("model-defaults");
    let model = config.model();
    assert_eq!(model.call_total_timeout_s, 300);
    assert_eq!(model.max_request_body_bytes, 8 * 1024 * 1024);
}

#[test]
fn call_total_timeout_must_cover_idle_timeout() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
timeout_s = 120
call_total_timeout_s = 60
"#,
        "total-below-idle",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_LIMIT");
    assert_eq!(error.field(), Some("model.m.call_total_timeout_s"));
}

#[test]
fn model_body_limit_must_be_positive_and_capped() {
    let zero = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
max_request_body_bytes = 0
"#,
        "body-zero",
    )
    .unwrap_err();
    assert_eq!(zero.code(), "CONFIG_LIMIT");
    assert_eq!(zero.field(), Some("model.m.max_request_body_bytes"));

    let too_large = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
max_request_body_bytes = 67108865
"#,
        "body-large",
    )
    .unwrap_err();
    assert_eq!(too_large.code(), "CONFIG_LIMIT");
    assert_eq!(too_large.field(), Some("model.m.max_request_body_bytes"));
}

#[test]
fn retry_budget_equal_to_idle_timeout_warns() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
api_key = "sk-x"
timeout_s = 120
call_total_timeout_s = 120
"#,
        "total-equal",
    )
    .unwrap();
    assert!(
        config
            .warnings()
            .iter()
            .any(|warning| warning.code == "CONFIG_RETRY_UNREACHABLE"),
        "{:?}",
        config.warnings()
    );
}

#[test]
fn model_capabilities_are_parsed() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
provider = "openai-compatible"
base_url = "https://api.deepseek.com"
model = "deepseek-v4-pro"
api_key = "sk-x"
reasoning = true
thinking = "high"
max_tokens = 384000
context_window = 1000000

[model.m.compat]
requires_reasoning_content = true
thinking_format = "deepseek"
supports_usage_in_streaming = true

[model.m.compat.reasoning_effort_map]
low = "high"
xhigh = "max"
"#,
        "capabilities",
    )
    .unwrap();

    let model = config.model();
    assert!(model.reasoning);
    assert_eq!(model.thinking.as_deref(), Some("high"));
    assert_eq!(model.max_tokens, Some(384_000));
    assert!(model.compat.requires_reasoning_content);
    assert!(model.compat.supports_usage_in_streaming);
    assert_eq!(model.compat.thinking_format, Some(ThinkingFormat::Deepseek));
    assert_eq!(
        model
            .compat
            .reasoning_effort_map
            .get("xhigh")
            .map(String::as_str),
        Some("max")
    );
}

#[test]
fn thinking_requires_reasoning() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
thinking = "high"
"#,
        "thinking-no-reasoning",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_FIELD");
    assert_eq!(error.field(), Some("model.m.thinking"));
}

#[test]
fn thinking_requires_a_format() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
reasoning = true
thinking = "high"
"#,
        "thinking-no-format",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_FIELD");
    assert_eq!(error.field(), Some("model.m.compat.thinking_format"));
}

#[test]
fn invalid_thinking_level_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
reasoning = true
thinking = "turbo"

[model.m.compat]
thinking_format = "deepseek"
"#,
        "thinking-level",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_FIELD");
    assert_eq!(error.field(), Some("model.m.thinking"));
}

#[test]
fn max_tokens_is_capped() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
max_tokens = 1000001
"#,
        "max-tokens",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_LIMIT");
    assert_eq!(error.field(), Some("model.m.max_tokens"));
}

#[test]
fn thinking_off_does_not_require_reasoning() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
thinking = "off"
"#,
        "thinking-off",
    )
    .unwrap();
    assert_eq!(config.model().thinking.as_deref(), Some("off"));
}

#[test]
fn anthropic_reasoning_is_accepted() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
provider = "anthropic"
base_url = "https://api.anthropic.com"
model = "claude"
reasoning = true
"#,
        "anthropic-reasoning",
    )
    .unwrap();
    assert!(config.model().reasoning);
}

#[test]
fn anthropic_thinking_budget_is_parsed() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
provider = "anthropic"
base_url = "https://api.anthropic.com"
model = "claude"
reasoning = true
thinking = "high"
max_tokens = 16000

[model.m.compat]
anthropic_thinking = "budget"

[model.m.compat.thinking_budget_map]
high = 8192
"#,
        "anthropic-thinking",
    )
    .unwrap();
    assert_eq!(
        config.model().compat.thinking_budget_map.get("high"),
        Some(&8192)
    );
}

#[test]
fn anthropic_adaptive_thinking_uses_the_effort_map() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
provider = "anthropic"
base_url = "https://api.anthropic.com"
model = "claude"
reasoning = true
thinking = "xhigh"
max_tokens = 16000

[model.m.compat]
anthropic_thinking = "adaptive"

[model.m.compat.reasoning_effort_map]
xhigh = "max"
"#,
        "anthropic-adaptive",
    )
    .unwrap();
    assert_eq!(
        config.model().compat.reasoning_effort_map.get("xhigh"),
        Some(&"max".to_owned())
    );
}

#[test]
fn anthropic_thinking_budget_must_fit_max_tokens() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
provider = "anthropic"
base_url = "https://api.anthropic.com"
model = "claude"
reasoning = true
thinking = "high"
max_tokens = 8192

[model.m.compat]
anthropic_thinking = "budget"

[model.m.compat.thinking_budget_map]
high = 8192
"#,
        "anthropic-thinking-budget",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_FIELD");
    assert_eq!(error.field(), Some("model.m.compat.thinking_budget_map"));
}

#[test]
fn reasoning_effort_map_keys_are_validated() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
reasoning = true
thinking = "high"

[model.m.compat]
thinking_format = "deepseek"

[model.m.compat.reasoning_effort_map]
turbo = "high"
"#,
        "effort-map",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_FIELD");
    assert_eq!(error.field(), Some("model.m.compat.reasoning_effort_map"));
}

#[test]
fn thinking_level_is_normalized() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
reasoning = true
thinking = " HIGH "

[model.m.compat]
thinking_format = "deepseek"
"#,
        "thinking-normalize",
    )
    .unwrap();
    assert_eq!(config.model().thinking.as_deref(), Some("high"));
    assert!(config
        .normalized()
        .iter()
        .any(|change| change.field == "model.m.thinking"));
}

#[test]
fn unsupported_provider_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
provider = "openai"
base_url = "https://example.com"
model = "m"
"#,
        "provider",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_FIELD");
    assert_eq!(error.field(), Some("model.m.provider"));
    assert!(error.message().contains("openai-compatible"), "{error}");
    assert!(error.fix().unwrap().contains("anthropic"), "{error}");
}

#[test]
fn tool_access_overrides_parse_and_apply() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[tools]
shell = "off"
job_output = "hidden"
read_file = "model"
"#,
        "tool-access",
    )
    .unwrap();
    assert_eq!(config.tools.get("shell"), Some(&ToolAccess::Off));
    assert_eq!(config.tools.get("job_output"), Some(&ToolAccess::Hidden));
    assert_eq!(config.tools.get("read_file"), Some(&ToolAccess::Model));

    let tools = agent_runtime::build_tools(&config).unwrap();
    let names: Vec<String> = tools
        .toolbox
        .specs()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    assert!(!names.contains(&"shell".to_owned()));
    assert!(!names.contains(&"job_output".to_owned()));
    assert!(names.contains(&"read_file".to_owned()));

    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[tools]
shell = "gone"
"#,
        "tool-access-bad",
    )
    .unwrap_err();
    assert_eq!(error.code(), "CONFIG_PARSE");

    let unknown = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[tools]
missing_tool = "off"
"#,
        "tool-access-unknown",
    )
    .unwrap();
    let error = agent_runtime::build_tools(&unknown)
        .err()
        .expect("unknown tool name must fail");
    assert!(error.to_string().contains("missing_tool"), "{error}");
}

#[test]
fn context_skills_and_model_input_are_parsed() {
    let config = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
context_window = 64000
input = ["text", "image"]
max_tokens = 4096

[context]
keep_recent_tokens = 8000
session_keep_turns = 2
memory_top_k = 3
soft_percent = 70
summary_max_tokens = 6000
memory_max_tokens = 3000
skill_catalog_max_tokens = 2000
active_skills_max_tokens = 9000
session_history_max_tokens = 18000

[skills]
roots = ["skills"]
trust_project = true
disabled = ["retired"]
max_active = 3
"#,
        "context",
    )
    .unwrap();
    let limits = config.context_limits();
    assert_eq!(limits.window_tokens, 64000);
    assert_eq!(limits.reserve_tokens, 4096);
    assert_eq!(limits.keep_recent_tokens, 8000);
    assert_eq!(limits.session_keep_turns, 2);
    assert_eq!(limits.memory_top_k, 3);
    assert_eq!(limits.soft_percent, 70);
    assert_eq!(limits.summary_max_tokens, 6000);
    assert_eq!(limits.memory_max_tokens, 3000);
    assert_eq!(limits.skill_catalog_max_tokens, 2000);
    assert_eq!(limits.active_skills_max_tokens, 9000);
    assert_eq!(limits.session_history_max_tokens, 18000);
    assert_eq!(limits.max_request_body_bytes, 8 * 1024 * 1024);
    assert_eq!(config.skills.disabled, vec!["retired".to_owned()]);
    assert_eq!(config.skills.max_active, 3);
    assert_eq!(config.model().input, vec!["text", "image"]);
    let roots = config.skill_roots(std::path::Path::new("/workspace"));
    assert_eq!(roots.len(), 2);
    assert!(roots[1].ends_with("workspace/.hip/skills"));
}

#[test]
fn unknown_input_modality_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
input = ["video"]
"#,
        "bad-input",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("model.m.input"));
}

#[test]
fn bad_context_threshold_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[context]
soft_percent = 0
"#,
        "bad-soft",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("context.soft_percent"));
}

#[test]
fn bad_context_component_budget_is_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[context]
summary_max_tokens = 0
"#,
        "bad-summary-budget",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("context.summary_max_tokens"));
}

#[test]
fn bad_skill_limits_are_rejected() {
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[skills]
max_active = 0
"#,
        "bad-max-active",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("skills.max_active"));
    let error = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"

[skills]
disabled = [" bad "]
"#,
        "bad-disabled",
    )
    .unwrap_err();
    assert_eq!(error.field(), Some("skills.disabled"));
}

#[test]
fn context_window_and_max_tokens_cross_limit_are_runtime_rules() {
    let zero = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
context_window = 0
"#,
        "zero-window",
    )
    .unwrap_err();
    assert_eq!(zero.code(), "CONFIG_LIMIT");
    assert_eq!(zero.field(), Some("model.m.context_window"));

    let cross = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
context_window = 4096
max_tokens = 4096
"#,
        "cross-limit",
    )
    .unwrap_err();
    assert_eq!(cross.code(), "CONFIG_LIMIT");
    assert_eq!(cross.field(), Some("model.m.max_tokens"));
    assert!(cross.message().contains("context_window"), "{cross}");
}

#[test]
fn model_validation_keeps_field_order_when_multiple_fields_are_invalid() {
    let first = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
context_window = 0
timeout_s = 0
"#,
        "order-context-before-timeout",
    )
    .unwrap_err();
    assert_eq!(first.code(), "CONFIG_LIMIT");
    assert_eq!(first.field(), Some("model.m.context_window"));

    let second = parse(
        r#"
[agent]
model = "m"

[model.m]
base_url = "https://example.com"
model = "m"
context_window = 4096
max_tokens = 4096
thinking = "high"
"#,
        "order-cross-before-thinking",
    )
    .unwrap_err();
    assert_eq!(second.code(), "CONFIG_LIMIT");
    assert_eq!(second.field(), Some("model.m.max_tokens"));
}
