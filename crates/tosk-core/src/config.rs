use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use secrecy::SecretString;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub llm: LlmSettings,
    #[serde(default)]
    pub prompts: PromptsSettings,
    #[serde(default)]
    pub session: SessionSettings,
    #[serde(default)]
    pub agent: AgentSettings,
    #[serde(default)]
    pub tools: ToolsSettings,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmSettings {
    pub endpoint: String,
    pub api_key: SecretString,
    pub model: String,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default = "default_context_window")]
    pub context_window: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromptsSettings {
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionSettings {
    pub db_path: PathBuf,
    #[serde(rename = "busy_timeout_ms", deserialize_with = "millis")]
    pub busy_timeout: Duration,
    pub compaction_threshold: f32,
    pub tail_tokens: u32,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSettings {
    pub max_steps: u32,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsSettings {
    #[serde(rename = "command_timeout_secs", deserialize_with = "secs")]
    pub command_timeout: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config io: {0}")]
    Io(#[from] std::io::Error),
    #[error("config parse: {0}")]
    Parse(String),
    #[error("config missing: {0}")]
    Missing(&'static str),
}

#[derive(Clone, Copy)]
enum Kind {
    Str,
    Num,
}

const ENV: [(&str, &str, &str, Kind); 13] = [
    ("LLM_ENDPOINT", "llm", "endpoint", Kind::Str),
    ("LLM_API_KEY", "llm", "api_key", Kind::Str),
    ("LLM_MODEL", "llm", "model", Kind::Str),
    ("LLM_TEMPERATURE", "llm", "temperature", Kind::Num),
    ("LLM_MAX_TOKENS", "llm", "max_tokens", Kind::Num),
    ("LLM_CONTEXT_WINDOW", "llm", "context_window", Kind::Num),
    ("TOSK_PROMPTS_DIR", "prompts", "dir", Kind::Str),
    ("TOSK_DB_PATH", "session", "db_path", Kind::Str),
    (
        "TOSK_BUSY_TIMEOUT_MS",
        "session",
        "busy_timeout_ms",
        Kind::Num,
    ),
    (
        "TOSK_COMPACTION_THRESHOLD",
        "session",
        "compaction_threshold",
        Kind::Num,
    ),
    ("TOSK_TAIL_TOKENS", "session", "tail_tokens", Kind::Num),
    ("TOSK_MAX_STEPS", "agent", "max_steps", Kind::Num),
    (
        "TOSK_COMMAND_TIMEOUT_SECS",
        "tools",
        "command_timeout_secs",
        Kind::Num,
    ),
];

const REQUIRED: [(&str, &str); 3] = [
    ("endpoint", "llm.endpoint"),
    ("api_key", "llm.api_key"),
    ("model", "llm.model"),
];

const DEFAULT_CONFIG: &str = "tosk.toml";

impl Default for PromptsSettings {
    /// Builds default prompts settings.
    ///
    /// - returns: `PromptsSettings`.
    fn default() -> Self {
        Self {
            dir: "prompts".into(),
        }
    }
}

impl Default for SessionSettings {
    /// Builds default session settings.
    ///
    /// - returns: `SessionSettings`.
    fn default() -> Self {
        Self {
            db_path: "tosk.db".into(),
            busy_timeout: Duration::from_secs(5),
            compaction_threshold: 0.8,
            tail_tokens: 8_000,
        }
    }
}

impl Default for AgentSettings {
    /// Builds default agent settings.
    ///
    /// - returns: `AgentSettings`.
    fn default() -> Self {
        Self { max_steps: 50 }
    }
}

impl Default for ToolsSettings {
    /// Builds default tools settings.
    ///
    /// - returns: `ToolsSettings`.
    fn default() -> Self {
        Self {
            command_timeout: Duration::from_secs(120),
        }
    }
}

impl Settings {
    /// Loads settings from the config file, the `.env` file and the process environment.
    ///
    /// - returns: `Settings` or `ConfigError`.
    pub fn load() -> Result<Settings, ConfigError> {
        let dotenv = read_dotenv(".env")?;
        let lookup = |key: &str| std::env::var(key).ok().or_else(|| dotenv.get(key).cloned());
        let toml = match lookup("TOSK_CONFIG").filter(|v| !v.trim().is_empty()) {
            Some(path) => std::fs::read_to_string(path)?,
            None => match std::fs::read_to_string(DEFAULT_CONFIG) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                other => other?,
            },
        };
        Self::from_sources(&toml, lookup)
    }

    /// Builds settings from config file text with environment overrides.
    ///
    /// - `toml`: config file contents.
    /// - `lookup`: returns the raw value for an environment variable name.
    /// - returns: `Settings` or `ConfigError`.
    pub fn from_sources(
        toml: &str,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Settings, ConfigError> {
        let mut root: Map<String, Value> =
            toml::from_str(toml).map_err(|e| ConfigError::Parse(e.to_string()))?;
        for (key, section, field, kind) in ENV {
            let Some(raw) = lookup(key).filter(|v| !v.trim().is_empty()) else {
                continue;
            };
            let value = match kind {
                Kind::Str => Value::String(raw),
                Kind::Num => serde_json::from_str::<serde_json::Number>(raw.trim())
                    .map(Value::Number)
                    .map_err(|_| ConfigError::Parse(format!("{key}: invalid value {raw:?}")))?,
            };
            let table = root
                .entry(section)
                .or_insert_with(|| Value::Object(Map::new()));
            let Value::Object(table) = table else {
                return Err(ConfigError::Parse(format!("{section} must be a table")));
            };
            table.insert(field.into(), value);
        }
        let llm = root.get("llm").and_then(Value::as_object);
        for (field, name) in REQUIRED {
            let present = llm
                .and_then(|t| t.get(field))
                .is_some_and(|v| v.as_str().is_none_or(|s| !s.trim().is_empty()));
            if !present {
                return Err(ConfigError::Missing(name));
            }
        }
        let settings: Settings = serde_json::from_value(Value::Object(root))
            .map_err(|e| ConfigError::Parse(e.to_string()))?;
        let threshold = settings.session.compaction_threshold;
        if !(threshold > 0.0 && threshold <= 1.0) {
            return Err(ConfigError::Parse(
                "compaction_threshold must be in (0, 1]".into(),
            ));
        }
        Ok(settings)
    }
}

/// Returns the default llm context window.
///
/// - returns: token count.
fn default_context_window() -> u32 {
    128_000
}

/// Deserializes a duration given in milliseconds.
///
/// - `d`: serde deserializer.
/// - returns: `Duration` or deserializer error.
fn millis<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    u64::deserialize(d).map(Duration::from_millis)
}

/// Deserializes a duration given in seconds.
///
/// - `d`: serde deserializer.
/// - returns: `Duration` or deserializer error.
fn secs<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    u64::deserialize(d).map(Duration::from_secs)
}

/// Reads key-value pairs from a dotenv file without touching the process environment.
///
/// - `path`: dotenv file path.
/// - returns: map of variables (empty if the file is absent) or `ConfigError`.
fn read_dotenv(path: &str) -> Result<HashMap<String, String>, ConfigError> {
    let iter = match dotenvy::from_path_iter(path) {
        Ok(iter) => iter,
        Err(dotenvy::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(HashMap::new());
        }
        Err(dotenvy::Error::Io(e)) => return Err(ConfigError::Io(e)),
        Err(e) => return Err(ConfigError::Parse(e.to_string())),
    };
    iter.map(|item| item.map_err(|e| ConfigError::Parse(e.to_string())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use secrecy::ExposeSecret;
    use std::io::Write;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn from_env(pairs: &[(&str, &str)]) -> Result<Settings, ConfigError> {
        Settings::from_sources("", lookup(pairs))
    }

    const ENV_REQUIRED: [(&str, &str); 3] = [
        ("LLM_ENDPOINT", "http://localhost:8080/v1/"),
        ("LLM_API_KEY", "secret"),
        ("LLM_MODEL", "test-model"),
    ];

    const FULL_TOML: &str = r#"
[llm]
endpoint = "http://file/v1/"
api_key = "file-key"
model = "file-model"
temperature = 0.3
max_tokens = 256
context_window = 2000

[prompts]
dir = "/file/prompts"

[session]
db_path = "/file/db.sqlite"
busy_timeout_ms = 250
compaction_threshold = 0.6
tail_tokens = 300

[agent]
max_steps = 4

[tools]
command_timeout_secs = 9
"#;

    #[test]
    fn defaults_apply_when_only_required_set() {
        let s = from_env(&ENV_REQUIRED).unwrap();
        assert_eq!(s.llm.endpoint, "http://localhost:8080/v1/");
        assert_eq!(s.llm.api_key.expose_secret(), "secret");
        assert_eq!(s.llm.model, "test-model");
        assert_eq!(s.llm.temperature, None);
        assert_eq!(s.llm.max_tokens, None);
        assert_eq!(s.llm.context_window, 128_000);
        assert_eq!(s.prompts.dir, PathBuf::from("prompts"));
        assert_eq!(s.session.db_path, PathBuf::from("tosk.db"));
        assert_eq!(s.session.busy_timeout, Duration::from_secs(5));
        assert_eq!(s.session.compaction_threshold, 0.8);
        assert_eq!(s.session.tail_tokens, 8_000);
        assert_eq!(s.agent.max_steps, 50);
        assert_eq!(s.tools.command_timeout, Duration::from_secs(120));
    }

    #[test]
    fn env_overrides_are_parsed() {
        let mut pairs = ENV_REQUIRED.to_vec();
        pairs.extend([
            ("LLM_TEMPERATURE", "0.2"),
            ("LLM_MAX_TOKENS", "512"),
            ("LLM_CONTEXT_WINDOW", "1000"),
            ("TOSK_PROMPTS_DIR", "/p"),
            ("TOSK_DB_PATH", "/db.sqlite"),
            ("TOSK_BUSY_TIMEOUT_MS", "100"),
            ("TOSK_COMPACTION_THRESHOLD", "0.5"),
            ("TOSK_TAIL_TOKENS", "200"),
            ("TOSK_MAX_STEPS", "3"),
            ("TOSK_COMMAND_TIMEOUT_SECS", "7"),
        ]);
        let s = from_env(&pairs).unwrap();
        assert_eq!(s.llm.temperature, Some(0.2));
        assert_eq!(s.llm.max_tokens, Some(512));
        assert_eq!(s.llm.context_window, 1000);
        assert_eq!(s.prompts.dir, PathBuf::from("/p"));
        assert_eq!(s.session.db_path, PathBuf::from("/db.sqlite"));
        assert_eq!(s.session.busy_timeout, Duration::from_millis(100));
        assert_eq!(s.session.compaction_threshold, 0.5);
        assert_eq!(s.session.tail_tokens, 200);
        assert_eq!(s.agent.max_steps, 3);
        assert_eq!(s.tools.command_timeout, Duration::from_secs(7));
    }

    #[test]
    fn toml_file_is_deserialized() {
        let s = Settings::from_sources(FULL_TOML, lookup(&[])).unwrap();
        assert_eq!(s.llm.endpoint, "http://file/v1/");
        assert_eq!(s.llm.api_key.expose_secret(), "file-key");
        assert_eq!(s.llm.model, "file-model");
        assert_eq!(s.llm.temperature, Some(0.3));
        assert_eq!(s.llm.max_tokens, Some(256));
        assert_eq!(s.llm.context_window, 2000);
        assert_eq!(s.prompts.dir, PathBuf::from("/file/prompts"));
        assert_eq!(s.session.db_path, PathBuf::from("/file/db.sqlite"));
        assert_eq!(s.session.busy_timeout, Duration::from_millis(250));
        assert_eq!(s.session.compaction_threshold, 0.6);
        assert_eq!(s.session.tail_tokens, 300);
        assert_eq!(s.agent.max_steps, 4);
        assert_eq!(s.tools.command_timeout, Duration::from_secs(9));
    }

    #[test]
    fn env_overrides_file() {
        let s = Settings::from_sources(
            FULL_TOML,
            lookup(&[("LLM_MODEL", "env-model"), ("TOSK_MAX_STEPS", "8")]),
        )
        .unwrap();
        assert_eq!(s.llm.model, "env-model");
        assert_eq!(s.agent.max_steps, 8);
        assert_eq!(s.llm.endpoint, "http://file/v1/");
        assert_eq!(s.session.tail_tokens, 300);
    }

    #[test]
    fn partial_section_keeps_other_defaults() {
        let toml =
            "[llm]\nendpoint = \"e\"\napi_key = \"k\"\nmodel = \"m\"\n[session]\ntail_tokens = 5\n";
        let s = Settings::from_sources(toml, lookup(&[])).unwrap();
        assert_eq!(s.session.tail_tokens, 5);
        assert_eq!(s.session.db_path, PathBuf::from("tosk.db"));
        assert_eq!(s.session.busy_timeout, Duration::from_secs(5));
    }

    #[test]
    fn empty_values_count_as_unset() {
        let mut pairs = ENV_REQUIRED.to_vec();
        pairs.push(("LLM_TEMPERATURE", ""));
        assert_eq!(from_env(&pairs).unwrap().llm.temperature, None);

        let err = from_env(&[
            ("LLM_ENDPOINT", " "),
            ("LLM_API_KEY", "k"),
            ("LLM_MODEL", "m"),
        ])
        .unwrap_err();
        assert!(matches!(err, ConfigError::Missing("llm.endpoint")));

        let toml = "[llm]\nendpoint = \"\"\napi_key = \"k\"\nmodel = \"m\"\n";
        let err = Settings::from_sources(toml, lookup(&[])).unwrap_err();
        assert!(matches!(err, ConfigError::Missing("llm.endpoint")));
    }

    #[test]
    fn missing_required_is_reported() {
        let err = from_env(&ENV_REQUIRED[..2]).unwrap_err();
        assert!(matches!(err, ConfigError::Missing("llm.model")));
    }

    #[test]
    fn invalid_values_are_rejected() {
        for (key, value) in [
            ("LLM_MAX_TOKENS", "-1"),
            ("TOSK_MAX_STEPS", "many"),
            ("TOSK_COMPACTION_THRESHOLD", "1.5"),
            ("TOSK_COMPACTION_THRESHOLD", "0"),
        ] {
            let mut pairs = ENV_REQUIRED.to_vec();
            pairs.push((key, value));
            let err = from_env(&pairs).unwrap_err();
            assert!(matches!(err, ConfigError::Parse(_)), "{key}={value}");
        }
    }

    #[test]
    fn invalid_toml_is_rejected() {
        for toml in [
            "[llm",
            "prompts = 1\n[llm]\nendpoint = \"e\"\napi_key = \"k\"\nmodel = \"m\"\n",
            "[llm]\nendpoint = \"e\"\napi_key = \"k\"\nmodel = \"m\"\ntypo = 1\n",
            "[llm]\nendpoint = \"e\"\napi_key = \"k\"\nmodel = \"m\"\n[agent]\nmax_steps = \"x\"\n",
        ] {
            let err = Settings::from_sources(toml, lookup(&[])).unwrap_err();
            assert!(matches!(err, ConfigError::Parse(_)), "{toml}");
        }
    }

    #[test]
    fn dotenv_file_is_read_and_absent_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        assert!(read_dotenv(path.to_str().unwrap()).unwrap().is_empty());

        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, "LLM_MODEL=from-file\nLLM_TEMPERATURE=").unwrap();
        let vars = read_dotenv(path.to_str().unwrap()).unwrap();
        assert_eq!(vars.get("LLM_MODEL").map(String::as_str), Some("from-file"));
        assert_eq!(vars.get("LLM_TEMPERATURE").map(String::as_str), Some(""));
    }
}
