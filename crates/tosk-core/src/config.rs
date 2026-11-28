use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use secrecy::SecretString;
use serde::{Deserialize, Deserializer};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub llm: LlmSettings,
    #[serde(default)]
    pub prompts: PromptsSettings,
    #[serde(default)]
    pub instructions: InstructionsSettings,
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
    pub model: String,
    #[serde(default = "default_api_key_env")]
    pub api_key_env: String,
    #[serde(skip, default = "empty_secret")]
    pub api_key: SecretString,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default = "default_context_window")]
    pub context_window: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PromptsSettings {
    pub system: Option<PathBuf>,
    pub compaction: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InstructionsSettings {
    pub global: PathBuf,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionSettings {
    pub db_path: PathBuf,
    #[serde(rename = "busy_timeout_ms", deserialize_with = "millis")]
    pub busy_timeout: Duration,
    pub compaction_threshold: f32,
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

#[derive(Debug, Clone)]
pub struct Dirs {
    pub tosk_home: PathBuf,
    pub user_home: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config io: {0}")]
    Io(#[from] std::io::Error),
    #[error("config parse: {0}")]
    Parse(String),
    #[error("config missing: {0}")]
    Missing(String),
}

const CONFIG_FILE: &str = "config.toml";

const DOTENV_FILE: &str = ".env";

const REQUIRED: [&str; 2] = ["endpoint", "model"];

impl Default for InstructionsSettings {
    /// Builds default instructions settings.
    ///
    /// - returns: `InstructionsSettings`.
    fn default() -> Self {
        Self {
            global: "AGENTS.md".into(),
            max_bytes: 32 * 1024,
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
    /// Loads settings from `config.toml` and the api key from the environment or `.env` in the working directory.
    ///
    /// - returns: `Settings` or `ConfigError`.
    pub fn load() -> Result<Settings, ConfigError> {
        Self::load_from(Path::new(""), |key| std::env::var(key).ok())
    }

    /// Builds settings from config file text and an api key lookup.
    ///
    /// - `toml`: config file contents.
    /// - `lookup`: returns the value of an environment variable by name.
    /// - returns: `Settings` or `ConfigError`.
    pub fn from_sources(
        toml: &str,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Settings, ConfigError> {
        let table: toml::Table = toml::from_str(toml).map_err(parse_error)?;
        let llm = table.get("llm").and_then(toml::Value::as_table);
        for field in REQUIRED {
            let present = llm
                .and_then(|t| t.get(field))
                .is_some_and(|v| v.as_str().is_none_or(|s| !s.trim().is_empty()));
            if !present {
                return Err(ConfigError::Missing(format!("llm.{field}")));
            }
        }
        let mut settings: Settings = toml::Value::Table(table).try_into().map_err(parse_error)?;
        let threshold = settings.session.compaction_threshold;
        if !(threshold > 0.0 && threshold <= 1.0) {
            return Err(ConfigError::Parse(
                "compaction_threshold must be in (0, 1]".into(),
            ));
        }
        let key = lookup(&settings.llm.api_key_env)
            .filter(|v| !v.trim().is_empty())
            .ok_or_else(|| ConfigError::Missing(settings.llm.api_key_env.clone()))?;
        settings.llm.api_key = SecretString::from(key);
        Ok(settings)
    }

    /// Loads settings from the config and dotenv files in a directory.
    ///
    /// - `dir`: directory with `config.toml` and `.env`.
    /// - `env`: returns the value of a process environment variable by name.
    /// - returns: `Settings` or `ConfigError`.
    fn load_from(
        dir: &Path,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Settings, ConfigError> {
        let toml = match std::fs::read_to_string(dir.join(CONFIG_FILE)) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(ConfigError::Missing(CONFIG_FILE.into()));
            }
            other => other?,
        };
        let dotenv = read_dotenv(&dir.join(DOTENV_FILE))?;
        Self::from_sources(&toml, |key| {
            env(key)
                .filter(|v| !v.is_empty())
                .or_else(|| dotenv.get(key).cloned())
        })
    }
}

/// Converts a toml error into a parse error.
///
/// - `e`: toml error.
/// - returns: `ConfigError::Parse`.
fn parse_error(e: impl std::fmt::Display) -> ConfigError {
    ConfigError::Parse(e.to_string())
}

/// Returns the default name of the api key variable.
///
/// - returns: variable name.
fn default_api_key_env() -> String {
    "LLM_API_KEY".into()
}

/// Returns an empty api key that is replaced after parsing.
///
/// - returns: empty `SecretString`.
fn empty_secret() -> SecretString {
    SecretString::from("")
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
fn read_dotenv(path: &Path) -> Result<HashMap<String, String>, ConfigError> {
    let iter = match dotenvy::from_path_iter(path) {
        Ok(iter) => iter,
        Err(dotenvy::Error::Io(e)) if e.kind() == ErrorKind::NotFound => {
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

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    const MINIMAL_TOML: &str = "[llm]\nendpoint = \"e\"\nmodel = \"m\"\n";

    const KEY: [(&str, &str); 1] = [("LLM_API_KEY", "secret")];

    const FULL_TOML: &str = r#"
[llm]
endpoint = "http://file/v1/"
model = "file-model"
api_key_env = "MY_KEY"
temperature = 0.3
max_tokens = 256
context_window = 2000

[prompts]
system = "/file/system.md"
compaction = "/file/compaction.md"

[instructions]
global = "/file/AGENTS.md"
max_bytes = 100

[session]
db_path = "/file/db.sqlite"
busy_timeout_ms = 250
compaction_threshold = 0.6

[agent]
max_steps = 4

[tools]
command_timeout_secs = 9
"#;

    #[test]
    fn defaults_apply_when_only_required_set() {
        let s = Settings::from_sources(MINIMAL_TOML, lookup(&KEY)).unwrap();
        assert_eq!(s.llm.endpoint, "e");
        assert_eq!(s.llm.model, "m");
        assert_eq!(s.llm.api_key_env, "LLM_API_KEY");
        assert_eq!(s.llm.api_key.expose_secret(), "secret");
        assert_eq!(s.llm.temperature, None);
        assert_eq!(s.llm.max_tokens, None);
        assert_eq!(s.llm.context_window, 128_000);
        assert_eq!(s.prompts.system, None);
        assert_eq!(s.prompts.compaction, None);
        assert_eq!(s.instructions.global, PathBuf::from("AGENTS.md"));
        assert_eq!(s.instructions.max_bytes, 32768);
        assert_eq!(s.session.db_path, PathBuf::from("tosk.db"));
        assert_eq!(s.session.busy_timeout, Duration::from_secs(5));
        assert_eq!(s.session.compaction_threshold, 0.8);
        assert_eq!(s.agent.max_steps, 50);
        assert_eq!(s.tools.command_timeout, Duration::from_secs(120));
    }

    #[test]
    fn toml_file_is_deserialized() {
        let s = Settings::from_sources(FULL_TOML, lookup(&[("MY_KEY", "file-key")])).unwrap();
        assert_eq!(s.llm.endpoint, "http://file/v1/");
        assert_eq!(s.llm.model, "file-model");
        assert_eq!(s.llm.api_key_env, "MY_KEY");
        assert_eq!(s.llm.api_key.expose_secret(), "file-key");
        assert_eq!(s.llm.temperature, Some(0.3));
        assert_eq!(s.llm.max_tokens, Some(256));
        assert_eq!(s.llm.context_window, 2000);
        assert_eq!(s.prompts.system, Some(PathBuf::from("/file/system.md")));
        assert_eq!(
            s.prompts.compaction,
            Some(PathBuf::from("/file/compaction.md"))
        );
        assert_eq!(s.instructions.global, PathBuf::from("/file/AGENTS.md"));
        assert_eq!(s.instructions.max_bytes, 100);
        assert_eq!(s.session.db_path, PathBuf::from("/file/db.sqlite"));
        assert_eq!(s.session.busy_timeout, Duration::from_millis(250));
        assert_eq!(s.session.compaction_threshold, 0.6);
        assert_eq!(s.agent.max_steps, 4);
        assert_eq!(s.tools.command_timeout, Duration::from_secs(9));
    }

    #[test]
    fn environment_does_not_override_settings() {
        let s = Settings::from_sources(
            MINIMAL_TOML,
            lookup(&[
                ("LLM_API_KEY", "k"),
                ("LLM_MODEL", "env-model"),
                ("LLM_ENDPOINT", "env-endpoint"),
                ("TOSK_MAX_STEPS", "8"),
                ("TOSK_DB_PATH", "/env.db"),
            ]),
        )
        .unwrap();
        assert_eq!(s.llm.model, "m");
        assert_eq!(s.llm.endpoint, "e");
        assert_eq!(s.agent.max_steps, 50);
        assert_eq!(s.session.db_path, PathBuf::from("tosk.db"));
    }

    #[test]
    fn partial_section_keeps_other_defaults() {
        let toml = format!("{MINIMAL_TOML}[session]\ncompaction_threshold = 0.3\n");
        let s = Settings::from_sources(&toml, lookup(&KEY)).unwrap();
        assert_eq!(s.session.compaction_threshold, 0.3);
        assert_eq!(s.session.db_path, PathBuf::from("tosk.db"));
        assert_eq!(s.session.busy_timeout, Duration::from_secs(5));
        let toml = format!("{MINIMAL_TOML}[instructions]\nmax_bytes = 10\n");
        let s = Settings::from_sources(&toml, lookup(&KEY)).unwrap();
        assert_eq!(s.instructions.max_bytes, 10);
        assert_eq!(s.instructions.global, PathBuf::from("AGENTS.md"));
    }

    #[test]
    fn missing_or_empty_required_is_reported() {
        for (toml, name) in [
            ("", "llm.endpoint"),
            ("[llm]\nmodel = \"m\"\n", "llm.endpoint"),
            ("[llm]\nendpoint = \" \"\nmodel = \"m\"\n", "llm.endpoint"),
            ("[llm]\nendpoint = \"e\"\n", "llm.model"),
            ("[llm]\nendpoint = \"e\"\nmodel = \"\"\n", "llm.model"),
        ] {
            let err = Settings::from_sources(toml, lookup(&KEY)).unwrap_err();
            assert!(
                matches!(&err, ConfigError::Missing(m) if m == name),
                "{toml}: {err:?}"
            );
        }
    }

    #[test]
    fn missing_or_empty_api_key_names_the_variable() {
        for pairs in [
            vec![],
            vec![("LLM_API_KEY", "")],
            vec![("LLM_API_KEY", " ")],
        ] {
            let err = Settings::from_sources(MINIMAL_TOML, lookup(&pairs)).unwrap_err();
            assert!(matches!(&err, ConfigError::Missing(m) if m == "LLM_API_KEY"));
        }
        let toml = format!("{MINIMAL_TOML}api_key_env = \"OTHER\"\n");
        let err = Settings::from_sources(&toml, lookup(&KEY)).unwrap_err();
        assert!(matches!(&err, ConfigError::Missing(m) if m == "OTHER"));
    }

    #[test]
    fn api_key_in_config_is_rejected() {
        let toml = format!("{MINIMAL_TOML}api_key = \"k\"\n");
        let err = Settings::from_sources(&toml, lookup(&KEY)).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    #[test]
    fn invalid_toml_is_rejected() {
        for toml in [
            "[llm".to_string(),
            format!("prompts = 1\n{MINIMAL_TOML}"),
            format!("{MINIMAL_TOML}typo = 1\n"),
            format!("{MINIMAL_TOML}[unknown]\nx = 1\n"),
            format!("{MINIMAL_TOML}[prompts]\ndir = \"prompts\"\n"),
            format!("{MINIMAL_TOML}[instructions]\nglobal = \"a\"\nextra = 1\n"),
            format!("{MINIMAL_TOML}[agent]\nmax_steps = \"x\"\n"),
            format!("{MINIMAL_TOML}max_tokens = -1\n"),
            format!("{MINIMAL_TOML}[session]\ncompaction_threshold = 1.5\n"),
            format!("{MINIMAL_TOML}[session]\ncompaction_threshold = 0.0\n"),
        ] {
            let err = Settings::from_sources(&toml, lookup(&KEY)).unwrap_err();
            assert!(matches!(err, ConfigError::Parse(_)), "{toml}");
        }
    }

    #[test]
    fn load_without_config_file_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "LLM_API_KEY=k\n").unwrap();
        let err = Settings::load_from(dir.path(), |_| None).unwrap_err();
        assert!(matches!(&err, ConfigError::Missing(m) if m == "config.toml"));
    }

    #[test]
    fn load_reads_api_key_from_env_then_dotenv() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), MINIMAL_TOML).unwrap();
        let err = Settings::load_from(dir.path(), |_| None).unwrap_err();
        assert!(matches!(&err, ConfigError::Missing(m) if m == "LLM_API_KEY"));

        std::fs::write(
            dir.path().join(".env"),
            "LLM_API_KEY=from-file\nLLM_MODEL=ignored\n",
        )
        .unwrap();
        let s = Settings::load_from(dir.path(), |_| None).unwrap();
        assert_eq!(s.llm.api_key.expose_secret(), "from-file");
        assert_eq!(s.llm.model, "m");

        let s = Settings::load_from(dir.path(), |key| {
            (key == "LLM_API_KEY").then(|| "from-env".to_string())
        })
        .unwrap();
        assert_eq!(s.llm.api_key.expose_secret(), "from-env");

        let s = Settings::load_from(dir.path(), |_| Some(String::new())).unwrap();
        assert_eq!(s.llm.api_key.expose_secret(), "from-file");
    }

    #[test]
    fn dotenv_file_is_read_and_absent_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".env");
        assert!(read_dotenv(&path).unwrap().is_empty());

        std::fs::write(&path, "LLM_API_KEY=from-file\nOTHER=\n").unwrap();
        let vars = read_dotenv(&path).unwrap();
        assert_eq!(
            vars.get("LLM_API_KEY").map(String::as_str),
            Some("from-file")
        );
        assert_eq!(vars.get("OTHER").map(String::as_str), Some(""));
    }
}
