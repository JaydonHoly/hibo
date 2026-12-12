//! 运行时配置：定位、加载、归一化、校验。
//!
//! 配置目录按 `--home` > `HIP_HOME` > `~/.hip` 解析。
//! 文件是 `<home>/config.toml`，含明文 api key，只允许当前用户读取。
//! 日志不读取本文件，配置损坏时仍可记录。

use agent_core::Limits;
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
const MAX_TURN_BUDGET_S: u64 = 86400;
const MAX_MODEL_TIMEOUT_S: u64 = 3600;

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
            Self::Env => "HIP_HOME",
            Self::Default => "default",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Home {
    pub path: PathBuf,
    pub source: HomeSource,
}

/// 定位配置目录。显式参数优先，其次是 `HIP_HOME`，最后是 `~/.hip`。
pub fn resolve_home(explicit: Option<PathBuf>) -> Result<Home, ConfigError> {
    let (candidate, source) = match explicit {
        Some(path) => (path, HomeSource::Flag),
        None => match std::env::var_os("HIP_HOME").filter(|value| !value.is_empty()) {
            Some(value) => (PathBuf::from(value), HomeSource::Env),
            None => {
                let home = dirs::home_dir().ok_or_else(|| {
                    ConfigError::new(
                        "CONFIG_HOME",
                        None,
                        None,
                        "cannot locate the home directory",
                        Some("set HIP_HOME or pass --home".to_owned()),
                    )
                })?;
                (home.join(".hip"), HomeSource::Default)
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

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    pub agent: AgentConfig,
    #[serde(default)]
    pub model: BTreeMap<String, ModelConfig>,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(skip)]
    home: PathBuf,
    #[serde(skip)]
    normalized: Vec<Normalized>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    #[serde(default = "default_agent_name")]
    pub name: String,
    pub model: String,
    #[serde(default)]
    pub system_prompt_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ServerConfig {
    pub bind: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8080".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StorageConfig {
    pub root: Option<PathBuf>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    #[serde(default = "default_provider")]
    pub provider: String,
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_timeout_s")]
    pub timeout_s: u64,
}

impl fmt::Debug for ModelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelConfig")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "***"))
            .field("timeout_s", &self.timeout_s)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LimitsConfig {
    pub parallel: usize,
    pub heavy: usize,
    pub in_flight: usize,
    pub call_timeout_s: u64,
    pub turn_budget_s: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            parallel: 32,
            heavy: 4,
            in_flight: 512,
            call_timeout_s: 120,
            turn_budget_s: 600,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ToolsConfig {
    pub enabled: Vec<String>,
}

impl Config {
    /// 读取 `<home>/config.toml`。文件不存在时写入模板，再按模板启动。
    pub fn load(home: &Path) -> Result<Loaded, ConfigError> {
        ensure_home(home)?;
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
            ConfigError::new("CONFIG_IO", Some(path.clone()), None, error, None)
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
        let text = fs::read_to_string(&path)
            .map_err(|error| ConfigError::new("CONFIG_IO", Some(path), None, error, None))?;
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
            ConfigError::new(
                "CONFIG_PARSE",
                Some(path),
                None,
                error,
                Some("fix the syntax near the reported line".to_owned()),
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

    pub fn system_prompt_path(&self) -> Option<PathBuf> {
        self.agent
            .system_prompt_file
            .as_ref()
            .map(|path| self.home.join(path))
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

    pub fn turn_budget(&self) -> Duration {
        Duration::from_secs(self.limits.turn_budget_s)
    }

    /// 与配置内容相关、与运行环境无关的告警。
    pub fn warnings(&self) -> Vec<Warning> {
        let mut warnings = Vec::new();
        for (name, model) in &self.model {
            if model.api_key.is_none() && !is_local(&model.base_url) {
                warnings.push(Warning {
                    code: "CONFIG_EMPTY_API_KEY",
                    message: format!("model {name:?} has no api_key; remote calls will fail"),
                    fix: Some(format!(
                        "set model.{name}.api_key or point base_url to a local model"
                    )),
                });
            }
        }
        warnings
    }

    fn normalize(&mut self) {
        let mut changes = Vec::new();
        trim(&mut self.agent.name, "agent.name", &mut changes);
        trim(&mut self.agent.model, "agent.model", &mut changes);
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
        }
        self.normalized = changes;
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.version == 0 || self.version > SUPPORTED_VERSION {
            return Err(self.error(
                "CONFIG_VERSION",
                "version",
                format!(
                    "config version {} is not supported (this build reads {SUPPORTED_VERSION})",
                    self.version
                ),
                "use a config written by this build",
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
            if model.provider.is_empty() {
                return Err(self.error(
                    "CONFIG_FIELD",
                    &format!("model.{name}.provider"),
                    "provider is empty",
                    "set provider, for example openai-compatible",
                ));
            }
            if let Err(message) = validate_base_url(&model.base_url) {
                return Err(self.error(
                    "CONFIG_FIELD",
                    &format!("model.{name}.base_url"),
                    message,
                    "use a full URL, for example https://api.deepseek.com",
                ));
            }
            if model.model.is_empty() {
                return Err(self.error(
                    "CONFIG_FIELD",
                    &format!("model.{name}.model"),
                    "model name is empty",
                    "set the provider model id",
                ));
            }
            if model.timeout_s == 0 || model.timeout_s > MAX_MODEL_TIMEOUT_S {
                return Err(self.error(
                    "CONFIG_LIMIT",
                    &format!("model.{name}.timeout_s"),
                    format!("timeout_s must be between 1 and {MAX_MODEL_TIMEOUT_S}"),
                    "pick a timeout in seconds",
                ));
            }
        }
        let limits = &self.limits;
        if limits.parallel == 0 || limits.parallel > MAX_PARALLEL {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.parallel",
                format!("parallel must be between 1 and {MAX_PARALLEL}"),
                "pick a per-turn concurrency limit",
            ));
        }
        if limits.heavy == 0 || limits.heavy > MAX_HEAVY {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.heavy",
                format!("heavy must be between 1 and {MAX_HEAVY}"),
                "pick a per-turn heavy limit",
            ));
        }
        if limits.in_flight == 0 || limits.in_flight > MAX_IN_FLIGHT {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.in_flight",
                format!("in_flight must be between 1 and {MAX_IN_FLIGHT}"),
                "pick a global concurrency limit",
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
        if limits.call_timeout_s == 0 || limits.call_timeout_s > MAX_CALL_TIMEOUT_S {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.call_timeout_s",
                format!("call_timeout_s must be between 1 and {MAX_CALL_TIMEOUT_S}"),
                "pick a timeout in seconds",
            ));
        }
        if limits.turn_budget_s == 0 || limits.turn_budget_s > MAX_TURN_BUDGET_S {
            return Err(self.error(
                "CONFIG_LIMIT",
                "limits.turn_budget_s",
                format!("turn_budget_s must be between 1 and {MAX_TURN_BUDGET_S}"),
                "pick a budget in seconds",
            ));
        }
        if let Err(message) = validate_bind(&self.server.bind) {
            return Err(self.error(
                "CONFIG_FIELD",
                "server.bind",
                message,
                "use host:port, for example 127.0.0.1:8080",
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
        }
        Ok(())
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

fn validate_base_url(base_url: &str) -> Result<(), String> {
    if !(base_url.starts_with("http://") || base_url.starts_with("https://")) {
        return Err("base_url must start with http:// or https://".to_owned());
    }
    let rest = base_url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or_default();
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.starts_with(':') {
        return Err("base_url has no host".to_owned());
    }
    if authority.chars().any(char::is_whitespace) {
        return Err("base_url host contains whitespace".to_owned());
    }
    Ok(())
}

fn validate_bind(bind: &str) -> Result<(), String> {
    let (host, port) = bind
        .rsplit_once(':')
        .ok_or_else(|| "bind has no port".to_owned())?;
    if host.trim().is_empty() {
        return Err("bind has no host".to_owned());
    }
    port.parse::<u16>()
        .map_err(|_| "bind port is not a number".to_owned())?;
    Ok(())
}

fn ensure_home(home: &Path) -> Result<(), ConfigError> {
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
        ConfigError::new("CONFIG_HOME", Some(home.to_owned()), None, error, None)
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
            fix: Some("move HIP_HOME outside the synced folder".to_owned()),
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

fn is_local(base_url: &str) -> bool {
    let rest = base_url.split("://").nth(1).unwrap_or(base_url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn default_version() -> u32 {
    1
}

fn default_agent_name() -> String {
    "default".to_owned()
}

fn default_provider() -> String {
    "openai-compatible".to_owned()
}

fn default_timeout_s() -> u64 {
    120
}
