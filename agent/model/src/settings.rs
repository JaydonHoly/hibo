//! 模型客户端配置、校验与 thinking 解析。这里只包含客户端实际使用的端点与协议字段。

use crate::ModelError;
use agent_core::ModelErrorKind;
use std::collections::BTreeMap;
use std::fmt;

pub const MIN_THINKING_BUDGET: u64 = 1024;
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: u64 = 8192;
pub const MAX_TIMEOUT_S: u64 = 3600;
pub const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_MAX_TOKENS: u64 = 1_000_000;

/// thinking 请求参数的 wire 形式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingFormat {
    /// 顶层 `reasoning_effort`。
    Openai,
    /// `thinking: {type}` 加 `reasoning_effort`。
    Deepseek,
    /// 顶层 `enable_thinking`。
    Qwen,
    /// `thinking: {type}`。
    Zai,
}

/// OpenAI 兼容端点的输出上限字段名。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MaxTokensField {
    #[default]
    MaxTokens,
    MaxCompletionTokens,
}

/// Anthropic extended thinking 的请求形式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnthropicThinking {
    /// `thinking: {type: enabled, budget_tokens}`。
    #[default]
    Budget,
    /// `thinking: {type: adaptive}` 加 `output_config.effort`。
    Adaptive,
}

/// 端点的兼容差异。只打开经过验证的项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCompat {
    /// 回放 assistant 消息时始终带 `reasoning_content`，缺失时写空串。
    pub requires_reasoning_content: bool,
    /// 纯工具调用的 assistant 消息用空串而不是 `null` 作为 content。
    pub requires_non_null_assistant_content: bool,
    /// 发送 `stream_options.include_usage`。
    pub supports_usage_in_streaming: bool,
    /// 端点是否在流里给 `finish_reason`。为 false 时，流结束即视为完成。
    pub supports_finish_reason: bool,
    /// thinking 参数的 wire 形式。
    pub thinking_format: Option<ThinkingFormat>,
    /// 把 thinking 级别映射到供应商的 effort 值。
    pub reasoning_effort_map: BTreeMap<String, String>,
    /// `max_tokens` 字段名。
    pub max_tokens_field: MaxTokensField,
    /// Anthropic extended thinking 的请求形式。
    pub anthropic_thinking: AnthropicThinking,
    /// Anthropic budget 模式下，thinking 级别到 `budget_tokens` 的映射。
    pub thinking_budget_map: BTreeMap<String, u64>,
}

impl Default for ModelCompat {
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

/// 模型客户端使用的配置。上下文窗口、输入模态和配置默认值属于 runtime 配置层。
#[derive(Clone, PartialEq, Eq)]
pub struct ClientSettings {
    pub provider: String,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<String>,
    pub timeout_s: u64,
    /// 一次模型调用的总墙钟上限，包含重试与退避。
    pub call_total_timeout_s: u64,
    /// 发给供应商的请求体字节上限。
    pub max_request_body_bytes: u64,
    /// 模型支持 thinking。为 false 时不解析 `reasoning_content`。
    pub reasoning: bool,
    /// thinking 级别：off/minimal/low/medium/high/xhigh/max。缺省用供应商默认。
    pub thinking: Option<String>,
    /// 输出 token 上限。
    pub max_tokens: Option<u64>,
    /// 端点的兼容差异。
    pub compat: ModelCompat,
}

impl fmt::Debug for ClientSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientSettings")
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
            .field("compat", &self.compat)
            .finish()
    }
}

impl ClientSettings {
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.timeout_s)
    }

    pub fn total_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.call_total_timeout_s)
    }

    /// 校验客户端配置不变量，不检查上下文窗口和媒体模态。
    pub fn validate(&self) -> Result<(), SettingsIssue> {
        self.validate_identity()?;
        self.validate_limits()?;
        self.validate_thinking()?;
        self.validate_compat()
    }

    /// provider、base_url 与模型 id。
    pub fn validate_identity(&self) -> Result<(), SettingsIssue> {
        let _ = self.protocol()?;
        validate_base_url(&self.base_url).map_err(|message| {
            SettingsIssue::field(
                "base_url",
                message,
                "use a full URL, for example https://api.deepseek.com",
            )
        })?;
        if self.model.is_empty() {
            return Err(SettingsIssue::field(
                "model",
                "model name is empty",
                "set the provider model id",
            ));
        }
        Ok(())
    }

    /// 超时、请求体与输出上限范围。`max_tokens < context_window` 由 runtime 校验。
    pub fn validate_limits(&self) -> Result<(), SettingsIssue> {
        if self.timeout_s == 0 || self.timeout_s > MAX_TIMEOUT_S {
            return Err(SettingsIssue::limit(
                "timeout_s",
                format!("timeout_s must be between 1 and {MAX_TIMEOUT_S}"),
                "pick a timeout in seconds",
            ));
        }
        if self.call_total_timeout_s == 0 || self.call_total_timeout_s > MAX_TIMEOUT_S {
            return Err(SettingsIssue::limit(
                "call_total_timeout_s",
                format!("call_total_timeout_s must be between 1 and {MAX_TIMEOUT_S}"),
                "pick a total budget in seconds",
            ));
        }
        if self.call_total_timeout_s < self.timeout_s {
            return Err(SettingsIssue::limit(
                "call_total_timeout_s",
                "call_total_timeout_s must be at least timeout_s",
                "raise call_total_timeout_s or lower timeout_s",
            ));
        }
        if self.max_request_body_bytes == 0 || self.max_request_body_bytes > MAX_BODY_BYTES {
            return Err(SettingsIssue::limit(
                "max_request_body_bytes",
                format!("max_request_body_bytes must be between 1 and {MAX_BODY_BYTES}"),
                "pick a request body limit in bytes",
            ));
        }
        if let Some(max_tokens) = self.max_tokens {
            if max_tokens == 0 || max_tokens > MAX_MAX_TOKENS {
                return Err(SettingsIssue::limit(
                    "max_tokens",
                    format!("max_tokens must be between 1 and {MAX_MAX_TOKENS}"),
                    "pick an output token limit",
                ));
            }
        }
        Ok(())
    }

    /// thinking 与 requires_reasoning_content 的组合约束。
    pub fn validate_thinking(&self) -> Result<(), SettingsIssue> {
        let protocol = self.protocol()?;
        if let Some(level) = &self.thinking {
            if !is_thinking_level(level) {
                return Err(SettingsIssue::field(
                    "thinking",
                    format!(
                        "thinking level {level:?} is not supported; use off, minimal, low, medium, high, xhigh, or max"
                    ),
                    "pick a supported thinking level",
                ));
            }
            if level != "off" {
                if !self.reasoning {
                    return Err(SettingsIssue::field(
                        "thinking",
                        "thinking requires reasoning = true",
                        "set reasoning = true for a thinking model",
                    ));
                }
                match protocol {
                    Protocol::Anthropic => {
                        if self.compat.thinking_format.is_some() {
                            return Err(SettingsIssue::field(
                                "compat.thinking_format",
                                "thinking_format is only for openai-compatible",
                                "remove compat.thinking_format for Anthropic models",
                            ));
                        }
                        validate_anthropic_level(self, level)?;
                    }
                    Protocol::OpenAiCompatible => {
                        if self.compat.thinking_format.is_none() {
                            return Err(SettingsIssue::field(
                                "compat.thinking_format",
                                "thinking requires compat.thinking_format",
                                "set compat.thinking_format to openai, deepseek, qwen, or zai",
                            ));
                        }
                    }
                }
            }
        }
        if self.compat.requires_reasoning_content && !self.reasoning {
            return Err(SettingsIssue::field(
                "compat.requires_reasoning_content",
                "requires_reasoning_content needs reasoning = true",
                "set reasoning = true or remove the compat flag",
            ));
        }
        Ok(())
    }

    /// 协议专属 compat 字段与映射表。
    pub fn validate_compat(&self) -> Result<(), SettingsIssue> {
        let protocol = self.protocol()?;
        match protocol {
            Protocol::Anthropic => {
                if self.compat.requires_reasoning_content
                    || self.compat.requires_non_null_assistant_content
                    || self.compat.supports_usage_in_streaming
                    || self.compat.thinking_format.is_some()
                    || self.compat.max_tokens_field != MaxTokensField::MaxTokens
                    || !self.compat.supports_finish_reason
                {
                    return Err(SettingsIssue::field(
                        "compat",
                        "this compat field is only for openai-compatible",
                        "remove the OpenAI-only compat fields for Anthropic models",
                    ));
                }
                if self.compat.anthropic_thinking == AnthropicThinking::Adaptive
                    && !self.compat.thinking_budget_map.is_empty()
                {
                    return Err(SettingsIssue::field(
                        "compat.thinking_budget_map",
                        "thinking_budget_map is only for budget thinking",
                        "remove the budget map or set anthropic_thinking = \"budget\"",
                    ));
                }
                validate_thinking_budget_map(self)?;
            }
            Protocol::OpenAiCompatible => {
                if self.compat.anthropic_thinking != AnthropicThinking::Budget
                    || !self.compat.thinking_budget_map.is_empty()
                {
                    return Err(SettingsIssue::field(
                        "compat.anthropic_thinking",
                        "anthropic_thinking fields are only for Anthropic models",
                        "remove them for openai-compatible models",
                    ));
                }
            }
        }
        for level in self.compat.reasoning_effort_map.keys() {
            if !is_thinking_level(level) {
                return Err(SettingsIssue::field(
                    "compat.reasoning_effort_map",
                    format!("reasoning_effort_map key {level:?} is not a thinking level"),
                    "use off, minimal, low, medium, high, xhigh, or max as keys",
                ));
            }
        }
        if protocol == Protocol::Anthropic
            && self.compat.anthropic_thinking == AnthropicThinking::Adaptive
        {
            for effort in self.compat.reasoning_effort_map.values() {
                if !matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
                    return Err(SettingsIssue::field(
                        "compat.reasoning_effort_map",
                        format!(
                            "adaptive thinking effort {effort:?} must be low, medium, high, xhigh, or max"
                        ),
                        "map thinking levels to a supported effort",
                    ));
                }
            }
        }
        Ok(())
    }

    fn protocol(&self) -> Result<Protocol, SettingsIssue> {
        Protocol::parse(&self.provider).ok_or_else(|| {
            let fix = format!("use one of: {}", Protocol::IDS.join(", "));
            SettingsIssue::field(
                "provider",
                format!("provider {:?} is not supported; {fix}", self.provider),
                fix,
            )
        })
    }

    pub(crate) fn default_thinking(&self, protocol: Protocol) -> Result<ThinkingPlan, ModelError> {
        let Some(level) = self.thinking.as_deref() else {
            return Ok(ThinkingPlan::None);
        };
        let parsed = ThinkingLevel::parse(level).ok_or_else(|| {
            ModelError::new(
                ModelErrorKind::Protocol,
                format!("thinking level {level:?} is not supported"),
            )
        })?;
        self.plan_for_level(protocol, parsed)
    }

    /// 校验按次 thinking 覆盖是否适用于当前配置。
    pub fn validate_thinking_override(&self, level: &str) -> Result<(), ModelError> {
        let protocol = Protocol::parse(&self.provider).ok_or_else(|| {
            ModelError::new(
                ModelErrorKind::Protocol,
                format!("provider {:?} is not supported", self.provider),
            )
        })?;
        self.override_thinking(protocol, level).map(|_| ())
    }

    pub(crate) fn override_thinking(
        &self,
        protocol: Protocol,
        level: &str,
    ) -> Result<ThinkingPlan, ModelError> {
        let normalized = level.trim().to_ascii_lowercase();
        let parsed = ThinkingLevel::parse(&normalized).ok_or_else(|| {
            ModelError::new(
                ModelErrorKind::Protocol,
                format!("thinking level {normalized:?} is not supported"),
            )
        })?;
        self.plan_for_level(protocol, parsed)
    }

    fn plan_for_level(
        &self,
        protocol: Protocol,
        level: ThinkingLevel,
    ) -> Result<ThinkingPlan, ModelError> {
        if level != ThinkingLevel::Off {
            if !self.reasoning {
                return Err(ModelError::new(
                    ModelErrorKind::Protocol,
                    "thinking requires reasoning = true",
                ));
            }
            if protocol == Protocol::OpenAiCompatible && self.compat.thinking_format.is_none() {
                return Err(ModelError::new(
                    ModelErrorKind::Protocol,
                    "thinking requires compat.thinking_format",
                ));
            }
        }
        match protocol {
            Protocol::OpenAiCompatible => {
                let Some(format) = self.compat.thinking_format else {
                    return Ok(ThinkingPlan::None);
                };
                let enabled = level != ThinkingLevel::Off;
                let plan = match format {
                    ThinkingFormat::Openai => {
                        let effort = if enabled {
                            self.compat
                                .reasoning_effort_map
                                .get(level.as_str())
                                .cloned()
                                .unwrap_or_else(|| level.as_str().to_owned())
                        } else {
                            self.compat
                                .reasoning_effort_map
                                .get("off")
                                .cloned()
                                .unwrap_or_else(|| "none".to_owned())
                        };
                        OpenAiThinking::Effort(effort)
                    }
                    ThinkingFormat::Deepseek => OpenAiThinking::Deepseek {
                        enabled,
                        effort: enabled.then(|| {
                            self.compat
                                .reasoning_effort_map
                                .get(level.as_str())
                                .cloned()
                                .unwrap_or_else(|| level.as_str().to_owned())
                        }),
                    },
                    ThinkingFormat::Qwen => OpenAiThinking::Qwen(enabled),
                    ThinkingFormat::Zai => OpenAiThinking::Zai(enabled),
                };
                Ok(ThinkingPlan::OpenAi(plan))
            }
            Protocol::Anthropic => {
                if level == ThinkingLevel::Off {
                    return Ok(ThinkingPlan::Anthropic(AnthropicPlan {
                        wire: AnthropicWire::None,
                        replay_history: false,
                    }));
                }
                let wire = resolve_anthropic_wire(self, level).map_err(|(_, message, _)| {
                    ModelError::new(ModelErrorKind::Protocol, message)
                })?;
                Ok(ThinkingPlan::Anthropic(AnthropicPlan {
                    wire,
                    replay_history: true,
                }))
            }
        }
    }
}

/// 校验问题类别，映射到配置错误码。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingIssueKind {
    Field,
    Limit,
}

/// 一条客户端配置校验问题。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsIssue {
    pub field: &'static str,
    pub kind: SettingIssueKind,
    pub message: String,
    pub fix: String,
}

impl SettingsIssue {
    pub fn field(field: &'static str, message: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            field,
            kind: SettingIssueKind::Field,
            message: message.into(),
            fix: fix.into(),
        }
    }

    pub fn limit(field: &'static str, message: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            field,
            kind: SettingIssueKind::Limit,
            message: message.into(),
            fix: fix.into(),
        }
    }
}

/// 客户端使用的 wire protocol。`provider` 字段的取值就是这些 id。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    OpenAiCompatible,
    Anthropic,
}

impl Protocol {
    pub const IDS: &'static [&'static str] = &["openai-compatible", "anthropic"];

    pub fn parse(id: &str) -> Option<Self> {
        match id {
            "openai-compatible" => Some(Self::OpenAiCompatible),
            "anthropic" => Some(Self::Anthropic),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai-compatible",
            Self::Anthropic => "anthropic",
        }
    }

    pub(crate) fn endpoint(self, base_url: &str) -> String {
        let base_url = base_url.trim_end_matches('/');
        match self {
            Self::OpenAiCompatible => format!("{base_url}/chat/completions"),
            Self::Anthropic => format!("{base_url}/v1/messages"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ThinkingLevel {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(Self::Off),
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// thinking 级别的合法取值。配置层与 API 入口共用。
pub fn is_thinking_level(value: &str) -> bool {
    ThinkingLevel::parse(value).is_some()
}

pub(crate) enum ThinkingPlan {
    None,
    OpenAi(OpenAiThinking),
    Anthropic(AnthropicPlan),
}

pub(crate) enum OpenAiThinking {
    Effort(String),
    Deepseek {
        enabled: bool,
        effort: Option<String>,
    },
    Qwen(bool),
    Zai(bool),
}

pub(crate) struct AnthropicPlan {
    pub(crate) wire: AnthropicWire,
    pub(crate) replay_history: bool,
}

pub(crate) enum AnthropicWire {
    None,
    Budget(u64),
    Adaptive(String),
}

fn validate_anthropic_level(settings: &ClientSettings, level: &str) -> Result<(), SettingsIssue> {
    let parsed = ThinkingLevel::parse(level).ok_or_else(|| {
        SettingsIssue::field(
            "thinking",
            format!("thinking level {level:?} is not supported"),
            "pick a supported thinking level",
        )
    })?;
    resolve_anthropic_wire(settings, parsed)
        .map(|_| ())
        .map_err(|(field, message, fix)| SettingsIssue::field(field, message, fix))
}

fn resolve_anthropic_wire(
    settings: &ClientSettings,
    level: ThinkingLevel,
) -> Result<AnthropicWire, (&'static str, String, &'static str)> {
    if level == ThinkingLevel::Off {
        return Ok(AnthropicWire::None);
    }
    let max_tokens = settings.max_tokens.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS);
    match settings.compat.anthropic_thinking {
        AnthropicThinking::Budget => {
            let budget = settings
                .compat
                .thinking_budget_map
                .get(level.as_str())
                .copied()
                .ok_or_else(|| {
                    (
                        "compat.thinking_budget_map",
                        format!(
                            "no thinking budget configured for level {:?}",
                            level.as_str()
                        ),
                        "add the level to compat.thinking_budget_map",
                    )
                })?;
            if budget < MIN_THINKING_BUDGET {
                return Err((
                    "compat.thinking_budget_map",
                    format!("thinking budget {budget} is below {MIN_THINKING_BUDGET}"),
                    "raise the budget to at least 1024 tokens",
                ));
            }
            if budget >= max_tokens {
                return Err((
                    "compat.thinking_budget_map",
                    format!("thinking budget {budget} must be less than max_tokens {max_tokens}"),
                    "raise max_tokens or lower the thinking budget",
                ));
            }
            Ok(AnthropicWire::Budget(budget))
        }
        AnthropicThinking::Adaptive => {
            let effort = settings
                .compat
                .reasoning_effort_map
                .get(level.as_str())
                .map(String::as_str)
                .unwrap_or(level.as_str());
            if !matches!(effort, "low" | "medium" | "high" | "xhigh" | "max") {
                return Err((
                    "compat.reasoning_effort_map",
                    format!(
                        "adaptive thinking level {:?} needs an effort mapping to low, medium, high, xhigh, or max",
                        level.as_str()
                    ),
                    "map the level to a supported effort",
                ));
            }
            Ok(AnthropicWire::Adaptive(effort.to_owned()))
        }
    }
}

fn validate_thinking_budget_map(settings: &ClientSettings) -> Result<(), SettingsIssue> {
    let max_tokens = settings.max_tokens.unwrap_or(DEFAULT_ANTHROPIC_MAX_TOKENS);
    for (level, budget) in &settings.compat.thinking_budget_map {
        if !is_thinking_level(level) {
            return Err(SettingsIssue::field(
                "compat.thinking_budget_map",
                format!("thinking_budget_map key {level:?} is not a thinking level"),
                "use off, minimal, low, medium, high, xhigh, or max as keys",
            ));
        }
        if *budget < MIN_THINKING_BUDGET {
            return Err(SettingsIssue::field(
                "compat.thinking_budget_map",
                format!("thinking budget {budget} is below {MIN_THINKING_BUDGET}"),
                "raise the budget to at least 1024 tokens",
            ));
        }
        if *budget >= max_tokens {
            return Err(SettingsIssue::field(
                "compat.thinking_budget_map",
                format!("thinking budget {budget} must be less than max_tokens {max_tokens}"),
                "raise max_tokens or lower the thinking budget",
            ));
        }
    }
    Ok(())
}

fn validate_base_url(base_url: &str) -> Result<(), String> {
    let (scheme, rest) = base_url
        .split_once("://")
        .ok_or_else(|| "base_url must start with http:// or https://".to_owned())?;
    if scheme != "http" && scheme != "https" {
        return Err("base_url must start with http:// or https://".to_owned());
    }
    if rest.is_empty() {
        return Err("base_url has no host".to_owned());
    }
    if rest.contains(['?', '#']) {
        return Err("base_url must not contain a query or fragment".to_owned());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return Err("base_url has no host".to_owned());
    }
    if authority.contains('@') {
        return Err("base_url must not contain credentials; use api_key".to_owned());
    }
    if authority.chars().any(char::is_whitespace) {
        return Err("base_url host contains whitespace".to_owned());
    }
    let (host, port) = split_host_port(authority)?;
    if host.is_empty() {
        return Err("base_url has no host".to_owned());
    }
    if port == Some(0) {
        return Err("base_url port must be between 1 and 65535".to_owned());
    }
    Ok(())
}

fn split_host_port(authority: &str) -> Result<(&str, Option<u16>), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| "base_url has an unterminated IPv6 host".to_owned())?;
        let port = match tail.strip_prefix(':') {
            Some(port) => Some(parse_port(port)?),
            None if tail.is_empty() => None,
            None => return Err("base_url has an invalid host:port".to_owned()),
        };
        return Ok((host, port));
    }
    match authority.rsplit_once(':') {
        None => Ok((authority, None)),
        Some((host, port)) => {
            if host.contains(':') {
                return Err(
                    "base_url must bracket the IPv6 host, for example http://[::1]:8080".to_owned(),
                );
            }
            Ok((host, Some(parse_port(port)?)))
        }
    }
}

fn parse_port(value: &str) -> Result<u16, String> {
    if value.is_empty() || !value.chars().all(|c| c.is_ascii_digit()) {
        return Err("base_url port is not a number".to_owned());
    }
    value
        .parse::<u16>()
        .map_err(|_| "base_url port must be between 1 and 65535".to_owned())
}
