//! 运行时配置：定位、加载、归一化、校验。
//!
//! 配置目录按 `--home` > `HIBO_HOME` > `~/.hibo` 解析。
//! 文件是 `<home>/config.toml`，含明文 api key，只允许当前用户读取。
//! 日志不读取本文件，配置损坏时仍可记录。
//! 错误文本不包含配置原文；api_key 值在错误文本中脱敏。

use agent_core::{ContextLimits, Limits, ToolAccess};
use agent_model::{
    AnthropicThinking, ClientSettings, MaxTokensField, ModelCompat, Protocol, SettingIssueKind,
    SettingsIssue, ThinkingFormat, DEFAULT_ANTHROPIC_MAX_TOKENS,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const CONFIG_FILE: &str = "config.toml";
pub const SUPPORTED_VERSION: u32 = 1;
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
pub const EXAMPLE: &str = include_str!("../../../config.example.toml");

const MAX_PARALLEL: usize = 4096;
const MAX_HEAVY: usize = 1024;
const MAX_IN_FLIGHT: usize = 65536;
const MAX_CALL_TIMEOUT_S: u64 = 3600;
const MAX_BATCH_BUDGET_S: u64 = 86400;
const MAX_STEPS: u32 = 10_000;
const IO_FIX: &str = "check that the file is readable and not open in another program";

#[derive(Debug, Clone)]
pub struct ConfigError {
    code: &'static str,
    path: Option<PathBuf>,
    field: Option<String>,
    message: String,
    fix: Option<String>,
}

impl ConfigError {
    fn new(
        code: &'static str,
        path: Option<PathBuf>,
        field: Option<String>,
        message: impl fmt::Display,
        fix: Option<String>,
    ) -> Self {
        Self {
            code,
            path,
            field,
            message: message.to_string(),
            fix,
        }
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn fix(&self) -> Option<&str> {
        self.fix.as_deref()
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.code)?;
        if let Some(path) = &self.path {
            write!(f, "{}: ", path.display())?;
        }
        write!(f, "{}", self.message)?;
        if let Some(fix) = &self.fix {
            write!(f, " (fix: {fix})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeSource {
    Flag,
    Env,
    Default,
}

impl HomeSource {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Env => "HIBO_HOME",
            Self::Default => "default",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Home {
    pub path: PathBuf,
    pub source: HomeSource,
}

/// 定位配置目录。显式参数优先，其次是 `HIBO_HOME`，最后是 `~/.hibo`。
pub fn resolve_home(explicit: Option<PathBuf>) -> Result<Home, ConfigError> {
    let (candidate, source) = match explicit {
        Some(path) => (path, HomeSource::Flag),
        None => match std::env::var_os("HIBO_HOME").filter(|value| !value.is_empty()) {
            Some(value) => (PathBuf::from(value), HomeSource::Env),
            None => {
                let home = dirs::home_dir().ok_or_else(|| {
                    ConfigError::new(
                        "CONFIG_HOME",
                        None,
                        None,
                        "cannot locate the home directory",
                        Some("set HIBO_HOME or pass --home".to_owned()),
                    )
                })?;
                (home.join(".hibo"), HomeSource::Default)
            }
        },
    };
    let path = std::path::absolute(expand_tilde(candidate)?).map_err(|error| {
        ConfigError::new(
            "CONFIG_HOME",
            None,
            None,
            error,
            Some("pass an absolute --home".to_owned()),
        )
    })?;
    Ok(Home { path, source })
}

fn expand_tilde(path: PathBuf) -> Result<PathBuf, ConfigError> {
    let text = path.to_string_lossy();
    if text == "~" {
        return dirs::home_dir()
            .ok_or_else(|| ConfigError::new("CONFIG_HOME", None, None, "cannot expand ~", None));
    }
    if let Some(rest) = text.strip_prefix("~/").or_else(|| text.strip_prefix("~\\")) {
        let home = dirs::home_dir()
            .ok_or_else(|| ConfigError::new("CONFIG_HOME", None, None, "cannot expand ~", None))?;
        return Ok(home.join(rest));
    }
    if text.starts_with('~') {
        return Err(ConfigError::new(
            "CONFIG_HOME",
            Some(path),
            None,
            "~user paths are not supported",
            Some("use an absolute path".to_owned()),
        ));
    }
    Ok(path)
}

#[derive(Debug)]
pub struct Loaded {
    pub config: Config,
    pub created: bool,
    pub warnings: Vec<Warning>,
}

#[derive(Debug, Clone)]
pub struct Warning {
    pub code: &'static str,
    pub message: String,
    pub fix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Normalized {
    pub field: String,
    pub change: &'static str,
}

/// `[model.<name>.compat]` 的 TOML schema。字段名、未知字段拒绝与默认值归 runtime。
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CompatConfig {
    pub requires_reasoning_content: bool,
    pub requires_non_null_assistant_content: bool,
    pub supports_usage_in_streaming: bool,
    pub supports_finish_reason: bool,
    #[serde(deserialize_with = "deserialize_thinking_format")]
    pub thinking_format: Option<ThinkingFormat>,
    pub reasoning_effort_map: BTreeMap<String, String>,
    #[serde(deserialize_with = "deserialize_max_tokens_field")]
    pub max_tokens_field: MaxTokensField,
    #[serde(deserialize_with = "deserialize_anthropic_thinking")]
    pub anthropic_thinking: AnthropicThinking,
    pub thinking_budget_map: BTreeMap<String, u64>,
}

impl Default for CompatConfig {
    fn default() -> Self {
        Self {
            requires_reasoning_content: false,
            requires_non_null_assistant_content: false,
            supports_usage_in_streaming: false,
            supports_finish_reason: true,
            thinking_format: None,
            reasoning_effort_map: BTreeMap::new(),
            max_tokens_field: MaxTokensField::MaxTokens,
            anthropic_thinking: AnthropicThinking::Budget,
            thinking_budget_map: BTreeMap::new(),
        }
    }
}

impl CompatConfig {
    fn client_compat(&self) -> ModelCompat {
        ModelCompat {
            requires_reasoning_content: self.requires_reasoning_content,
            requires_non_null_assistant_content: self.requires_non_null_assistant_content,
            supports_usage_in_streaming: self.supports_usage_in_streaming,
            supports_finish_reason: self.supports_finish_reason,
            thinking_format: self.thinking_format,
            reasoning_effort_map: self.reasoning_effort_map.clone(),
            max_tokens_field: self.max_tokens_field,
            anthropic_thinking: self.anthropic_thinking,
            thinking_budget_map: self.thinking_budget_map.clone(),
        }
    }
}

fn deserialize_thinking_format<'de, D>(deserializer: D) -> Result<Option<ThinkingFormat>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    match value.as_deref() {
        None => Ok(None),
        Some("openai") => Ok(Some(ThinkingFormat::Openai)),
        Some("deepseek") => Ok(Some(ThinkingFormat::Deepseek)),
        Some("qwen") => Ok(Some(ThinkingFormat::Qwen)),
        Some("zai") => Ok(Some(ThinkingFormat::Zai)),
        Some(other) => Err(<D::Error as serde::de::Error>::unknown_variant(
            other,
            &["openai", "deepseek", "qwen", "zai"],
        )),
    }
}

fn deserialize_max_tokens_field<'de, D>(deserializer: D) -> Result<MaxTokensField, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    match value.as_str() {
        "max_tokens" => Ok(MaxTokensField::MaxTokens),
        "max_completion_tokens" => Ok(MaxTokensField::MaxCompletionTokens),
        other => Err(<D::Error as serde::de::Error>::unknown_variant(
            other,
            &["max_tokens", "max_completion_tokens"],
        )),
    }
}

fn deserialize_anthropic_thinking<'de, D>(deserializer: D) -> Result<AnthropicThinking, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    match value.as_str() {
        "budget" => Ok(AnthropicThinking::Budget),
        "adaptive" => Ok(AnthropicThinking::Adaptive),
        other => Err(<D::Error as serde::de::Error>::unknown_variant(
            other,
            &["budget", "adaptive"],
        )),
    }
}

/// `[model.*]` 条目的 TOML 配置。端点字段转成 `ClientSettings`；上下文与媒体能力留在 runtime。
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntryConfig {
    #[serde(default = "default_model_provider")]
    pub provider: String,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_model_timeout_s")]
    pub timeout_s: u64,
    #[serde(default = "default_model_total_timeout_s")]
    pub call_total_timeout_s: u64,
    #[serde(default = "default_model_body_bytes")]
    pub max_request_body_bytes: u64,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default = "default_context_window")]
    pub context_window: u64,
    #[serde(default = "default_input")]
    pub input: Vec<String>,
    #[serde(default)]
    pub compat: CompatConfig,
}

fn default_model_provider() -> String {
    "openai-compatible".to_owned()
}

fn default_model_timeout_s() -> u64 {
    120
}

fn default_model_total_timeout_s() -> u64 {
    300
}

fn default_model_body_bytes() -> u64 {
    8 * 1024 * 1024
}

fn default_context_window() -> u64 {
    128_000
}

fn default_input() -> Vec<String> {
    vec!["text".to_owned()]
}

impl ModelEntryConfig {
    pub fn client_settings(&self) -> ClientSettings {
        ClientSettings {
            provider: self.provider.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            timeout_s: self.timeout_s,
            call_total_timeout_s: self.call_total_timeout_s,
            max_request_body_bytes: self.max_request_body_bytes,
            reasoning: self.reasoning,
            thinking: self.thinking.clone(),
            max_tokens: self.max_tokens,
            compat: self.compat.client_compat(),
        }
    }

    /// 模型是否接受某个输入模态。
    pub fn accepts(&self, modality: &str) -> bool {
        self.input.iter().any(|item| item == modality)
    }
}

impl fmt::Debug for ModelEntryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelEntryConfig")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("timeout_s", &self.timeout_s)
            .field("call_total_timeout_s", &self.call_total_timeout_s)
            .field("max_request_body_bytes", &self.max_request_body_bytes)
            .field("reasoning", &self.reasoning)
            .field("thinking", &self.thinking)
            .field("max_tokens", &self.max_tokens)
            .field("context_window", &self.context_window)
            .field("input", &self.input)
            .field("compat", &self.compat)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub storage: StorageConfig,
    pub agent: AgentConfig,
    #[serde(default)]
    pub model: BTreeMap<String, ModelEntryConfig>,
    #[serde(default)]
    pub limits: LimitsConfig,
    /// 上下文预算与压缩参数。
    #[serde(default)]
    pub context: ContextConfig,
    /// Skill 目录配置。
    #[serde(default)]
    pub skills: SkillsConfig,
    /// 按工具名覆盖访问级别；未列出的工具使用 `Tool::access()` 的声明值。
    #[serde(default)]
    pub tools: BTreeMap<String, ToolAccess>,
    #[serde(skip)]
    home: PathBuf,
    #[serde(skip)]
    normalized: Vec<Normalized>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ContextConfig {
    pub keep_recent_tokens: u64,
    pub session_keep_turns: usize,
    pub memory_top_k: usize,
    pub soft_percent: u8,
    pub summary_max_tokens: u64,
    pub memory_max_tokens: u64,
    pub skill_catalog_max_tokens: u64,
    pub active_skills_max_tokens: u64,
    pub session_history_max_tokens: u64,
}

impl Default for ContextConfig {
    fn default() -> Self {
        let defaults = ContextLimits::default();
        Self {
            keep_recent_tokens: defaults.keep_recent_tokens,
            session_keep_turns: defaults.session_keep_turns,
            memory_top_k: defaults.memory_top_k,
            soft_percent: defaults.soft_percent,
            summary_max_tokens: defaults.summary_max_tokens,
            memory_max_tokens: defaults.memory_max_tokens,
            skill_catalog_max_tokens: defaults.skill_catalog_max_tokens,
            active_skills_max_tokens: defaults.active_skills_max_tokens,
            session_history_max_tokens: defaults.session_history_max_tokens,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SkillsConfig {
    /// 相对 home 或绝对路径的 Skill 根目录。空时使用 `<home>/skills`。
    pub roots: Vec<String>,
    /// 为 true 时额外加载 `<workspace>/.hibo/skills`。
    pub trust_project: bool,
    /// 禁用的 Skill 名。禁用后目录不列出，加载被拒绝。
    pub disabled: Vec<String>,
    /// 一个会话最多同时激活的 Skill 数量。
    pub max_active: usize,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            trust_project: false,
            disabled: Vec::new(),
            max_active: 8,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub model: String,
    #[serde(default)]
    pub system_prompt: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StorageConfig {
    pub root: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    pub parallel: usize,
    pub heavy: usize,
    pub in_flight: usize,
    pub call_timeout_s: u64,
    pub batch_budget_s: u64,
    pub max_steps: u32,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            parallel: 32,
            heavy: 4,
            in_flight: 512,
            call_timeout_s: 120,
            batch_budget_s: 600,
            max_steps: 128,
        }
    }
}

impl Config {
    /// 读取 `<home>/config.toml`。文件不存在时写入模板，再按模板启动。
    pub fn load(home: &Path) -> Result<Loaded, ConfigError> {
        prepare_home(home)?;
        let path = home.join(CONFIG_FILE);
        if path.is_dir() {
            return Err(ConfigError::new(
                "CONFIG_PATH",
                Some(path),
                None,
                "config path is a directory",
                Some("remove the directory".to_owned()),
            ));
        }
        let created = if path.exists() {
            false
        } else {
            write_template(home)?
        };
        let metadata = fs::metadata(&path).map_err(|error| {
            ConfigError::new(
                "CONFIG_IO",
                Some(path.clone()),
                None,
                error,
                Some(IO_FIX.to_owned()),
            )
        })?;
        if metadata.len() > MAX_CONFIG_BYTES {
            return Err(ConfigError::new(
                "CONFIG_SIZE",
                Some(path),
                None,
                format!("config file exceeds {MAX_CONFIG_BYTES} bytes"),
                Some("keep config.toml under 1 MiB".to_owned()),
            ));
        }
        let bytes = fs::read(&path).map_err(|error| {
            ConfigError::new(
                "CONFIG_IO",
                Some(path.clone()),
                None,
                error,
                Some(IO_FIX.to_owned()),
            )
        })?;
        let text = String::from_utf8(bytes).map_err(|_| {
            ConfigError::new(
                "CONFIG_ENCODING",
                Some(path.clone()),
                None,
                "config file is not valid UTF-8",
                Some("save config.toml as UTF-8".to_owned()),
            )
        })?;
        let config = Self::parse(&text, home)?;
        let mut warnings = config.warnings();
        warnings.extend(load_warnings(home, &config));
        Ok(Loaded {
            config,
            created,
            warnings,
        })
    }

    /// 从文本解析并校验。`home` 用于解析相对路径。
    pub fn parse(text: &str, home: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let home = home.into();
        let path = home.join(CONFIG_FILE);
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        if text.trim().is_empty() {
            return Err(ConfigError::new(
                "CONFIG_EMPTY",
                Some(path),
                None,
                "config file is empty",
                Some("delete the file to regenerate it".to_owned()),
            ));
        }
        let mut config: Config = toml::from_str(text).map_err(|error| {
            let message = redact_secrets(text, &single_line(error.message()));
            let message = match error.span() {
                Some(span) if !message.starts_with("missing field") => {
                    let (line, column) = line_column(text, span.start);
                    format!("line {line}, column {column}: {message}")
                }
                _ => message,
            };
            ConfigError::new(
                "CONFIG_PARSE",
                Some(path.clone()),
                None,
                message,
                Some(
                    "fix the reported key or value, or delete config.toml to regenerate it"
                        .to_owned(),
                ),
            )
        })?;
        config.home = home;
        config.normalize();
        config.validate()?;
        Ok(config)
    }

    pub fn path(&self) -> PathBuf {
        self.home.join(CONFIG_FILE)
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn normalized(&self) -> &[Normalized] {
        &self.normalized
    }

    /// 数据根：`storage.root` 相对 `home` 解析；缺省为 `<home>/data`。
    pub fn data_root(&self) -> PathBuf {
        match &self.storage.root {
            Some(root) => self.home.join(root),
            None => self.home.join("data"),
        }
    }

    /// 当前选中的模型条目。`validate` 保证该条目存在。
    pub fn model(&self) -> &ModelEntryConfig {
        &self.model[&self.agent.model]
    }

    /// 用户提供的系统提示词。缺省时使用内置指令。
    pub fn system_prompt(&self) -> Option<&str> {
        self.agent.system_prompt.as_deref()
    }

    /// 最终生效的系统提示词。模型客户端只接收调用方传入的值。
    pub fn system_prompt_or_default(&self) -> &str {
        self.system_prompt()
            .unwrap_or(agent_core::DEFAULT_SYSTEM_PROMPT)
    }

    pub fn limits(&self) -> Limits {
        Limits {
            parallel: self.limits.parallel,
            heavy: self.limits.heavy,
            in_flight: self.limits.in_flight,
        }
    }

    pub fn call_timeout(&self) -> Duration {
        Duration::from_secs(self.limits.call_timeout_s)
    }

    /// 单批工具执行的墙钟上限。一个 turn 可以包含多批。
    pub fn batch_budget(&self) -> Duration {
        Duration::from_secs(self.limits.batch_budget_s)
    }

    /// 一个 turn 最多执行的工具批数。达到上限后 turn 终止。
    pub fn max_steps(&self) -> u32 {
        self.limits.max_steps
    }

    /// 当前模型的上下文预算与压缩参数。
    pub fn context_limits(&self) -> ContextLimits {
        let model = self.model();
        let window = model.context_window;
        let default_reserve = match Protocol::parse(&model.provider) {
            Some(Protocol::Anthropic) => DEFAULT_ANTHROPIC_MAX_TOKENS,
            _ => 4_096,
        };
        let reserve = model
            .max_tokens
            .unwrap_or(default_reserve)
            .min(window.saturating_sub(1))
            .max(1);
        let available = window.saturating_sub(reserve).max(1);
        ContextLimits {
            window_tokens: window,
            reserve_tokens: reserve,
            keep_recent_tokens: self.context.keep_recent_tokens.min(available),
            session_keep_turns: self.context.session_keep_turns,
            memory_top_k: self.context.memory_top_k,
            soft_percent: self.context.soft_percent,
            summary_max_tokens: self.context.summary_max_tokens.min(available),
            memory_max_tokens: self.context.memory_max_tokens.min(available),
            skill_catalog_max_tokens: self.context.skill_catalog_max_tokens.min(available),
            active_skills_max_tokens: self.context.active_skills_max_tokens.min(available),
            session_history_max_tokens: self.context.session_history_max_tokens.min(available),
            max_request_body_bytes: model.max_request_body_bytes,
        }
    }

    /// Skill 根目录。配置为空时使用 `<home>/skills`；项目目录需显式信任。
    pub fn skill_roots(&self, workspace: &Path) -> Vec<PathBuf> {
        let mut roots = if self.skills.roots.is_empty() {
            vec![self.home.join("skills")]
        } else {
            self.skills
                .roots
                .iter()
                .map(|root| self.home.join(root))
                .collect()
        };
        if self.skills.trust_project {
            roots.push(workspace.join(".hibo").join("skills"));
        }
        roots
    }

    /// 按配置组装标准工具箱（不含记忆/Skill 工具）。用于配置校验与 CLI 辅助。
    pub fn build_tools(config: &Config) -> std::io::Result<agent_tools::StandardTools> {
        agent_tools::standard_with_tools(
            &config.data_root(),
            agent_tools::JobLimits::default(),
            Vec::new(),
            &config.tools,
        )
    }

    /// 转成 SDK 使用的纯数据配置。文件、home 和 CLI 相关状态不进入 SDK。
    pub fn agent_config(&self, workspace: &Path) -> agent_runtime::AgentConfig {
        let entry = self.model();
        agent_runtime::AgentConfig {
            data_root: self.data_root(),
            workspace: workspace.to_path_buf(),
            model: agent_runtime::ModelConfig {
                settings: entry.client_settings(),
                context_window: entry.context_window,
                input: entry.input.clone(),
            },
            limits: self.limits(),
            call_timeout: self.call_timeout(),
            batch_budget: self.batch_budget(),
            max_steps: self.max_steps(),
            context: self.context_limits(),
            system_prompt: self.system_prompt_or_default().to_owned(),
            tools: self.tools.clone(),
            skills: Some(agent_runtime::SkillsAgentConfig {
                roots: self.skill_roots(workspace),
                disabled: self.skills.disabled.clone(),
                max_active: self.skills.max_active,
            }),
            enable_memory: true,
        }
    }

    /// 与配置内容相关、与运行环境无关的告警。
    pub fn warnings(&self) -> Vec<Warning> {
        let mut warnings = Vec::new();
        for (name, model) in &self.model {
            if model.api_key.is_none() && !is_local(&model.base_url) {
                warnings.push(Warning {
                    code: "CONFIG_EMPTY_API_KEY",
                    message: format!("model {name:?} has no api_key; remote calls may fail"),
                    fix: Some(format!(
                        "set model.{name}.api_key or point base_url to a local model"
                    )),
                });
            }
            if model.api_key.is_some()
                && !is_local(&model.base_url)
                && model.base_url.starts_with("http://")
            {
                warnings.push(Warning {
                    code: "CONFIG_PLAINTEXT_KEY",
                    message: format!(
                        "model {name:?} sends api_key over plain http to {}",
                        model.base_url
                    ),
                    fix: Some("use https:// for remote models".to_owned()),
                });
            }
            if model.call_total_timeout_s == model.timeout_s {
                warnings.push(Warning {
                    code: "CONFIG_RETRY_UNREACHABLE",
                    message: format!(
                        "model {name:?} has call_total_timeout_s equal to timeout_s; a slow first wait can leave no budget for retries"
                    ),
                    fix: Some("raise call_total_timeout_s above timeout_s".to_owned()),
                });
            }
        }
        if self.limits.call_timeout_s > self.limits.batch_budget_s {
            warnings.push(Warning {
                code: "CONFIG_TIMEOUT_UNREACHABLE",
                message: format!(
                    "call_timeout_s {} exceeds batch_budget_s {}; the batch budget ends each call first",
                    self.limits.call_timeout_s, self.limits.batch_budget_s
                ),
                fix: Some("raise batch_budget_s or lower call_timeout_s".to_owned()),
            });
        }
        warnings
    }

    fn normalize(&mut self) {
        let mut changes = Vec::new();
        trim(&mut self.agent.model, "agent.model", &mut changes);
        if let Some(prompt) = self.agent.system_prompt.take() {
            let trimmed = prompt.trim().to_owned();
            if trimmed.is_empty() {
                changes.push(Normalized {
                    field: "agent.system_prompt".to_owned(),
                    change: "empty value removed",
                });
            } else {
                if trimmed != prompt {
                    changes.push(Normalized {
                        field: "agent.system_prompt".to_owned(),
                        change: "trimmed",
                    });
                }
                self.agent.system_prompt = Some(trimmed);
            }
        }
        if let Some(root) = &mut self.storage.root {
            let text = root.as_os_str().to_string_lossy().trim().to_owned();
            if text != root.as_os_str().to_string_lossy() {
                *root = PathBuf::from(text);
                changes.push(Normalized {
                    field: "storage.root".to_owned(),
                    change: "trimmed",
                });
            }
        }
        for (name, model) in self.model.iter_mut() {
            let field = |key: &str| format!("model.{name}.{key}");
            trim(&mut model.provider, &field("provider"), &mut changes);
            trim(&mut model.model, &field("model"), &mut changes);
            trim(&mut model.base_url, &field("base_url"), &mut changes);
            let stripped = model.base_url.trim_end_matches('/').to_owned();
            if stripped != model.base_url {
                model.base_url = stripped;
                changes.push(Normalized {
                    field: field("base_url"),
                    change: "trailing slash removed",
                });
            }
            if let Some(key) = model.api_key.take() {
                let trimmed = key.trim().to_owned();
                if trimmed.is_empty() {
                    changes.push(Normalized {
                        field: field("api_key"),
                        change: "empty key removed",
                    });
                } else {
                    if trimmed != key {
                        changes.push(Normalized {
                            field: field("api_key"),
                            change: "trimmed",
                        });
                    }
                    model.api_key = Some(trimmed);
                }
            }
            if let Some(level) = model.thinking.take() {
                let normalized = level.trim().to_ascii_lowercase();
                if normalized.is_empty() {
                    changes.push(Normalized {
                        field: field("thinking"),
                        change: "empty value removed",
                    });
                } else {
                    if normalized != level {
                        changes.push(Normalized {
                            field: field("thinking"),
                            change: "normalized",
                        });
                    }
                    model.thinking = Some(normalized);
                }
            }
        }
        self.normalized = changes;
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.version == 0 || self.version > SUPPORTED_VERSION {
            return Err(self.error(
                "CONFIG_VERSION",
                "version",
                format!(
                    "config version {} is not supported (this build reads 1 to {SUPPORTED_VERSION})",
                    self.version
                ),
                "delete config.toml to regenerate it with this build",
            ));
        }
        if self.context.keep_recent_tokens == 0 || self.context.keep_recent_tokens > 1_000_000 {
            return Err(self.error(
                "CONFIG_LIMIT",
                "context.keep_recent_tokens",
                "keep_recent_tokens must be between 1 and 1000000",
                "pick a recent-token budget",
            ));
        }
        if self.context.session_keep_turns == 0 || self.context.session_keep_turns > 64 {
            return Err(self.error(
                "CONFIG_LIMIT",
                "context.session_keep_turns",
                "session_keep_turns must be between 1 and 64",
                "pick how many recent turns stay verbatim",
            ));
        }
        if self.context.memory_top_k == 0 || self.context.memory_top_k > 100 {
            return Err(self.error(
                "CONFIG_LIMIT",
                "context.memory_top_k",
                "memory_top_k must be between 1 and 100",
                "pick how many memory records to inject",
            ));
        }
        if self.context.soft_percent == 0 || self.context.soft_percent > 100 {
            return Err(self.error(
                "CONFIG_LIMIT",
                "context.soft_percent",
                "soft_percent must be between 1 and 100",
                "pick a soft threshold percent",
            ));
        }
        for (field, value) in [
            ("summary_max_tokens", self.context.summary_max_tokens),
            ("memory_max_tokens", self.context.memory_max_tokens),
            (
                "skill_catalog_max_tokens",
                self.context.skill_catalog_max_tokens,
            ),
            (
                "active_skills_max_tokens",
                self.context.active_skills_max_tokens,
            ),
            (
                "session_history_max_tokens",
                self.context.session_history_max_tokens,
            ),
        ] {
            if value == 0 || value > 10_000_000 {
                return Err(self.error(
                    "CONFIG_LIMIT",
                    &format!("context.{field}"),
                    format!("{field} must be between 1 and 10000000"),
                    "pick a token budget for this context component",
                ));
            }
        }
        if self.skills.max_active == 0 || self.skills.max_active > 64 {
            return Err(self.error(
                "CONFIG_LIMIT",
                "skills.max_active",
                "max_active must be between 1 and 64",
                "pick the maximum number of active skills",
            ));
        }
        if self
            .skills
            .disabled
            .iter()
            .any(|name| name.trim().is_empty() || name.trim() != name)
        {
            return Err(self.error(
                "CONFIG_FIELD",
                "skills.disabled",
                "disabled skill names must be non-empty without surrounding whitespace",
                "remove empty names or trim whitespace",
            ));
        }
        if self.agent.model.is_empty() {
            return Err(self.error(
                "CONFIG_FIELD",
                "agent.model",
                "agent.model is empty",
                "name one of the [model] entries",
            ));
        }
        if !self.model.contains_key(&self.agent.model) {
            return Err(self.error(
                "CONFIG_FIELD",
                "agent.model",
                format!(
                    "agent.model {:?} is not defined in [model]",
                    self.agent.model
                ),
                "add the [model] entry or change agent.model",
            ));
        }
        let mut seen = BTreeMap::new();
        for (name, model) in &self.model {
            if name.is_empty() || name.trim() != name {
                return Err(self.error(
                    "CONFIG_FIELD",
                    "model",
                    format!("model name {name:?} is empty or has surrounding whitespace"),
                    "rename the [model] entry",
                ));
            }
            if let Some(previous) = seen.insert(name.to_lowercase(), name) {
                return Err(self.error(
                    "CONFIG_FIELD",
                    "model",
                    format!("model names {previous:?} and {name:?} differ only by case"),
                    "rename one of them",
                ));
            }
            let settings = model.client_settings();
            settings
                .validate_identity()
                .map_err(|issue| self.model_issue(name, issue))?;
            if model.context_window == 0 || model.context_window > 100_000_000 {
                return Err(self.error(
                    "CONFIG_LIMIT",
                    &format!("model.{name}.context_window"),
                    "context_window must be between 1 and 100000000",
                    "set the model context window in tokens",
                ));
            }
            for modality in &model.input {
                if !matches!(modality.as_str(), "text" | "image" | "audio") {
                    return Err(self.error(
                        "CONFIG_FIELD",
                        &format!("model.{name}.input"),
                        format!("input modality {modality:?} is not supported"),
                        "use text, image, or audio",
                    ));
                }
            }
            settings
                .validate_limits()
                .map_err(|issue| self.model_issue(name, issue))?;
            if let Some(max_tokens) = model.max_tokens {
                if max_tokens >= model.context_window {
                    return Err(self.error(
                        "CONFIG_LIMIT",
                        &format!("model.{name}.max_tokens"),
                        format!(
                            "max_tokens {max_tokens} must be less than context_window {}",
                            model.context_window
                        ),
                        "lower max_tokens or raise context_window",
                    ));
                }
            }
            settings
                .validate_thinking()
                .map_err(|issue| self.model_issue(name, issue))?;
            settings
                .validate_compat()
                .map_err(|issue| self.model_issue(name, issue))?;
        }
        let limits = &self.limits;
        if limits.parallel == 0 || limits.parallel > MAX_PARALLEL {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.parallel",
                format!("parallel must be between 1 and {MAX_PARALLEL}"),
                "pick a per-class concurrency limit",
            ));
        }
        if limits.heavy == 0 || limits.heavy > MAX_HEAVY {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.heavy",
                format!("heavy must be between 1 and {MAX_HEAVY}"),
                "pick a per-class heavy limit",
            ));
        }
        if limits.in_flight == 0 || limits.in_flight > MAX_IN_FLIGHT {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.in_flight",
                format!("in_flight must be between 1 and {MAX_IN_FLIGHT}"),
                "pick a global in-flight limit",
            ));
        }
        if limits.in_flight < limits.parallel {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.in_flight",
                "in_flight must be at least parallel",
                "raise in_flight or lower parallel",
            ));
        }
        if limits.in_flight < limits.heavy {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.in_flight",
                "in_flight must be at least heavy",
                "raise in_flight or lower heavy",
            ));
        }
        if limits.call_timeout_s == 0 || limits.call_timeout_s > MAX_CALL_TIMEOUT_S {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.call_timeout_s",
                format!("call_timeout_s must be between 1 and {MAX_CALL_TIMEOUT_S}"),
                "pick a timeout in seconds",
            ));
        }
        if limits.batch_budget_s == 0 || limits.batch_budget_s > MAX_BATCH_BUDGET_S {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.batch_budget_s",
                format!("batch_budget_s must be between 1 and {MAX_BATCH_BUDGET_S}"),
                "pick a budget in seconds",
            ));
        }
        if limits.max_steps == 0 || limits.max_steps > MAX_STEPS {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.max_steps",
                format!("max_steps must be between 1 and {MAX_STEPS}"),
                "pick a limit on tool batches per turn",
            ));
        }
        if let Some(root) = &self.storage.root {
            if root.as_os_str().is_empty() || root.to_string_lossy().trim().is_empty() {
                return Err(self.error(
                    "CONFIG_FIELD",
                    "storage.root",
                    "storage.root is empty",
                    "remove the field to use <home>/data",
                ));
            }
            if root.components().any(|part| part.as_os_str() == "..") {
                return Err(self.error(
                    "CONFIG_FIELD",
                    "storage.root",
                    "storage.root must not contain ..",
                    "use an absolute path outside home, or keep the data under home",
                ));
            }
            let data_root = self.data_root();
            if data_root.exists() && !data_root.is_dir() {
                return Err(self.error(
                    "CONFIG_FIELD",
                    "storage.root",
                    "storage.root points to a file",
                    "point storage.root to a directory or remove it",
                ));
            }
        }
        Ok(())
    }
    fn model_issue(&self, name: &str, issue: SettingsIssue) -> ConfigError {
        let code = match issue.kind {
            SettingIssueKind::Field => "CONFIG_FIELD",
            SettingIssueKind::Limit => "CONFIG_LIMIT",
        };
        self.error(
            code,
            &format!("model.{name}.{}", issue.field),
            issue.message,
            &issue.fix,
        )
    }

    fn error(
        &self,
        code: &'static str,
        field: &str,
        message: impl fmt::Display,
        fix: &str,
    ) -> ConfigError {
        ConfigError::new(
            code,
            Some(self.path()),
            Some(field.to_owned()),
            message,
            Some(fix.to_owned()),
        )
    }
}

fn trim(value: &mut String, field: &str, changes: &mut Vec<Normalized>) {
    let trimmed = value.trim().to_owned();
    if trimmed != *value {
        *value = trimmed;
        changes.push(Normalized {
            field: field.to_owned(),
            change: "trimmed",
        });
    }
}

/// 把 span 的字节偏移转成 1 起始的行号与列号（列按字符计）。
fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let offset = (0..=offset)
        .rev()
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(0);
    let before = &text.as_bytes()[..offset];
    let line = before.iter().filter(|byte| **byte == b'\n').count() + 1;
    let line_start = before
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map(|index| index + 1)
        .unwrap_or(0);
    let column = text[line_start..offset].chars().count() + 1;
    (line, column)
}

/// 把错误文本压成一行。
fn single_line(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 从错误文本中移除 api_key 的值。解析消息不带原文；这里再兜一层。
fn redact_secrets(raw: &str, message: &str) -> String {
    let mut message = message.to_owned();
    for value in secret_values(raw) {
        if message.contains(&value) {
            message = message.replace(&value, "[redacted]");
        }
    }
    message
}

/// 收集配置中 api_key 的值。支持表、点号和内联表写法。
fn secret_values(raw: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut rest = raw;
    while let Some(index) = rest.find("api_key") {
        rest = &rest[index + "api_key".len()..];
        let after = rest.trim_start();
        let Some(after) = after.strip_prefix('=') else {
            continue;
        };
        let after = after.trim_start();
        let value = if let Some(after) = after.strip_prefix('"') {
            after.split('"').next().unwrap_or_default()
        } else if let Some(after) = after.strip_prefix('\'') {
            after.split('\'').next().unwrap_or_default()
        } else {
            after
                .split(|c: char| c.is_whitespace() || c == ',' || c == '}' || c == '#')
                .next()
                .unwrap_or_default()
        };
        if value.len() >= 8 {
            values.push(value.to_owned());
        }
    }
    values
}

/// 创建 home 目录。新目录在 Unix 设为 0700。已存在的目录不改权限。
pub fn prepare_home(home: &Path) -> Result<(), ConfigError> {
    if home.exists() {
        if !home.is_dir() {
            return Err(ConfigError::new(
                "CONFIG_HOME",
                Some(home.to_owned()),
                None,
                "home is not a directory",
                Some("pass a directory path".to_owned()),
            ));
        }
        return Ok(());
    }
    fs::create_dir_all(home).map_err(|error| {
        ConfigError::new(
            "CONFIG_HOME",
            Some(home.to_owned()),
            None,
            error,
            Some("check that the parent directory is writable".to_owned()),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(home, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_template(home: &Path) -> Result<bool, ConfigError> {
    let target = home.join(CONFIG_FILE);
    let temp = home.join(format!(".{CONFIG_FILE}.{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(EXAMPLE.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, &target)?;
        Ok(())
    };
    if let Err(error) = write() {
        let _ = fs::remove_file(&temp);
        if target.exists() {
            return Ok(false);
        }
        return Err(ConfigError::new(
            "CONFIG_IO",
            Some(target),
            None,
            error,
            Some("check that the home directory is writable".to_owned()),
        ));
    }
    Ok(true)
}

fn load_warnings(home: &Path, config: &Config) -> Vec<Warning> {
    let mut warnings = Vec::new();
    #[cfg(unix)]
    if let Some(warning) = permission_warning(&config.path()) {
        warnings.push(warning);
    }
    #[cfg(unix)]
    if config.data_root().starts_with(home) {
        if let Some(warning) = home_permission_warning(home) {
            warnings.push(warning);
        }
    }
    if !config.data_root().starts_with(home) {
        warnings.push(Warning {
            code: "CONFIG_DATA_OUTSIDE_HOME",
            message: format!(
                "data root {} is outside home; its directory permissions are not managed by this app",
                config.data_root().display()
            ),
            fix: Some(
                "keep the data under home or restrict the data directory permissions".to_owned(),
            ),
        });
    }
    #[cfg(windows)]
    if let Some(profile) = dirs::home_dir() {
        if outside_profile(home, &profile) {
            warnings.push(Warning {
                code: "CONFIG_HOME_SHARED",
                message: format!(
                    "home {} is outside the user profile; config.toml is protected by inherited Windows ACLs only",
                    home.display()
                ),
                fix: Some(
                    "pass --home inside the user profile or restrict the directory ACL".to_owned(),
                ),
            });
        }
    }
    let lower = home.to_string_lossy().to_lowercase();
    if ["onedrive", "dropbox", "icloud", "google drive"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        warnings.push(Warning {
            code: "CONFIG_SYNCED",
            message: format!(
                "{} looks like a synced folder; config.toml contains a plaintext api_key",
                home.display()
            ),
            fix: Some("move HIBO_HOME outside the synced folder".to_owned()),
        });
    }
    if lower.contains("systemprofile") {
        warnings.push(Warning {
            code: "CONFIG_SERVICE_PROFILE",
            message: "home resolves to a service profile; the config may be invisible to the user"
                .to_owned(),
            fix: Some("pass --home explicitly in service deployments".to_owned()),
        });
    }
    let default_root = home.join("data");
    if config.storage.root.is_some() && default_root.exists() && config.data_root() != default_root
    {
        warnings.push(Warning {
            code: "CONFIG_DATA_MOVED",
            message: format!(
                "data root is {} but previous data remains at {}",
                config.data_root().display(),
                default_root.display()
            ),
            fix: Some("point storage.root back to the old data or move the data".to_owned()),
        });
    }
    warnings
}

#[cfg(windows)]
fn outside_profile(home: &Path, profile: &Path) -> bool {
    let home = home.to_string_lossy().to_lowercase();
    let profile = profile.to_string_lossy().to_lowercase();
    if home == profile {
        return false;
    }
    !(home.starts_with(&format!("{profile}\\")) || home.starts_with(&format!("{profile}/")))
}

#[cfg(unix)]
fn permission_warning(path: &Path) -> Option<Warning> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path).ok()?.permissions().mode() & 0o777;
    if mode & 0o077 == 0 {
        return None;
    }
    Some(Warning {
        code: "CONFIG_PERMISSIONS",
        message: format!(
            "{} is readable by other users (mode {mode:o})",
            path.display()
        ),
        fix: Some("chmod 600 the file".to_owned()),
    })
}

#[cfg(unix)]
fn home_permission_warning(home: &Path) -> Option<Warning> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(home).ok()?.permissions().mode() & 0o777;
    if mode & 0o077 == 0 {
        return None;
    }
    Some(Warning {
        code: "CONFIG_HOME_PERMISSIONS",
        message: format!(
            "{} is readable by other users (mode {mode:o})",
            home.display()
        ),
        fix: Some("chmod 700 the home directory".to_owned()),
    })
}

fn is_local(base_url: &str) -> bool {
    let rest = base_url.split("://").nth(1).unwrap_or(base_url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(rest),
        None => authority.split(':').next().unwrap_or(authority),
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn default_version() -> u32 {
    1
}
