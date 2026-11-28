use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use secrecy::SecretString;

#[derive(Debug, Clone)]
pub struct Settings {
    pub llm: LlmSettings,
    pub prompts: PromptsSettings,
    pub session: SessionSettings,
    pub agent: AgentSettings,
    pub tools: ToolsSettings,
}

#[derive(Debug, Clone)]
pub struct LlmSettings {
    pub endpoint: String,
    pub api_key: SecretString,
    pub model: String,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub context_window: u32,
}

#[derive(Debug, Clone)]
pub struct PromptsSettings {
    pub dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct SessionSettings {
    pub db_path: PathBuf,
    pub busy_timeout: Duration,
    pub compaction_threshold: f32,
    pub tail_tokens: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct AgentSettings {
    pub max_steps: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolsSettings {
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

impl Settings {
    /// Loads settings from the process environment and the `.env` file in the current directory.
    ///
    /// - returns: `Settings` or `ConfigError`.
    pub fn load() -> Result<Settings, ConfigError> {
        let file = read_dotenv(".env")?;
        Self::from_lookup(|key| std::env::var(key).ok().or_else(|| file.get(key).cloned()))
    }

    /// Builds settings from a key lookup function.
    ///
    /// - `lookup`: returns the raw value for a variable name.
    /// - returns: `Settings` or `ConfigError`.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Settings, ConfigError> {
        let get = |key: &str| lookup(key).filter(|v| !v.trim().is_empty());
        let required = |key: &'static str| get(key).ok_or(ConfigError::Missing(key));

        let compaction_threshold = parse_or(&get, "TOSK_COMPACTION_THRESHOLD", 0.8f32)?;
        if !(compaction_threshold > 0.0 && compaction_threshold <= 1.0) {
            return Err(ConfigError::Parse(
                "TOSK_COMPACTION_THRESHOLD must be in (0, 1]".into(),
            ));
        }

        Ok(Settings {
            llm: LlmSettings {
                endpoint: required("LLM_ENDPOINT")?,
                api_key: SecretString::from(required("LLM_API_KEY")?),
                model: required("LLM_MODEL")?,
                temperature: parse_opt(&get, "LLM_TEMPERATURE")?,
                max_tokens: parse_opt(&get, "LLM_MAX_TOKENS")?,
                context_window: parse_or(&get, "LLM_CONTEXT_WINDOW", 128_000)?,
            },
            prompts: PromptsSettings {
                dir: get("TOSK_PROMPTS_DIR")
                    .unwrap_or_else(|| "prompts".into())
                    .into(),
            },
            session: SessionSettings {
                db_path: get("TOSK_DB_PATH")
                    .unwrap_or_else(|| "tosk.db".into())
                    .into(),
                busy_timeout: Duration::from_millis(parse_or(&get, "TOSK_BUSY_TIMEOUT_MS", 5_000)?),
                compaction_threshold,
                tail_tokens: parse_or(&get, "TOSK_TAIL_TOKENS", 8_000)?,
            },
            agent: AgentSettings {
                max_steps: parse_or(&get, "TOSK_MAX_STEPS", 50)?,
            },
            tools: ToolsSettings {
                command_timeout: Duration::from_secs(parse_or(
                    &get,
                    "TOSK_COMMAND_TIMEOUT_SECS",
                    120,
                )?),
            },
        })
    }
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

/// Parses an optional variable.
///
/// - `get`: variable lookup.
/// - `key`: variable name.
/// - returns: parsed value, `None` if unset, or `ConfigError::Parse`.
fn parse_opt<T: FromStr>(
    get: &impl Fn(&str) -> Option<String>,
    key: &str,
) -> Result<Option<T>, ConfigError> {
    get(key)
        .map(|raw| {
            raw.trim()
                .parse()
                .map_err(|_| ConfigError::Parse(format!("{key}: invalid value {raw:?}")))
        })
        .transpose()
}

/// Parses a variable with a default.
///
/// - `get`: variable lookup.
/// - `key`: variable name.
/// - `default`: value used when the variable is unset.
/// - returns: parsed value or `ConfigError::Parse`.
fn parse_or<T: FromStr>(
    get: &impl Fn(&str) -> Option<String>,
    key: &str,
    default: T,
) -> Result<T, ConfigError> {
    Ok(parse_opt(get, key)?.unwrap_or(default))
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

    const REQUIRED: [(&str, &str); 3] = [
        ("LLM_ENDPOINT", "http://localhost:8080/v1/"),
        ("LLM_API_KEY", "secret"),
        ("LLM_MODEL", "test-model"),
    ];

    #[test]
    fn defaults_apply_when_only_required_set() {
        let s = Settings::from_lookup(lookup(&REQUIRED)).unwrap();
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
    fn overrides_are_parsed() {
        let mut pairs = REQUIRED.to_vec();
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
        let s = Settings::from_lookup(lookup(&pairs)).unwrap();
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
    fn empty_values_count_as_unset() {
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("LLM_TEMPERATURE", ""));
        let s = Settings::from_lookup(lookup(&pairs)).unwrap();
        assert_eq!(s.llm.temperature, None);

        let err = Settings::from_lookup(lookup(&[
            ("LLM_ENDPOINT", " "),
            ("LLM_API_KEY", "k"),
            ("LLM_MODEL", "m"),
        ]))
        .unwrap_err();
        assert!(matches!(err, ConfigError::Missing("LLM_ENDPOINT")));
    }

    #[test]
    fn missing_required_is_reported() {
        let err = Settings::from_lookup(lookup(&REQUIRED[..2])).unwrap_err();
        assert!(matches!(err, ConfigError::Missing("LLM_MODEL")));
    }

    #[test]
    fn invalid_values_are_rejected() {
        for (key, value) in [
            ("LLM_MAX_TOKENS", "-1"),
            ("TOSK_MAX_STEPS", "many"),
            ("TOSK_COMPACTION_THRESHOLD", "1.5"),
            ("TOSK_COMPACTION_THRESHOLD", "0"),
        ] {
            let mut pairs = REQUIRED.to_vec();
            pairs.push((key, value));
            let err = Settings::from_lookup(lookup(&pairs)).unwrap_err();
            assert!(matches!(err, ConfigError::Parse(_)), "{key}={value}");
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
