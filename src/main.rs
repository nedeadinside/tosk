mod agent;
mod config;
mod llm;
mod repl;
mod session;
mod tools;

use anyhow::{Context, Result};
use genai::adapter::AdapterKind;
use genai::chat::{ChatMessage, ChatOptions, ChatRequest};
use genai::resolver::{AuthData, Endpoint, ServiceTargetResolver};
use genai::{Client, ModelIden, ServiceTarget};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
struct LlmConfig {
    /// LLM_ENDPOINT
    llm_endpoint: String,
    /// LLM_API_KEY
    llm_api_key: String,
    /// LLM_MODEL
    llm_model: String,
    /// LLM_TEMPERATURE
    llm_temperature: Option<f64>,
    /// LLM_MAX_TOKENS
    llm_max_tokens: Option<u32>,
}

impl LlmConfig {
    fn from_dotenv(path: &str) -> Result<Self> {
        let vars = dotenvy::from_path_iter(path)
            .with_context(|| format!("failed to open {path}"))?
            .collect::<Result<Vec<(String, String)>, _>>()
            .with_context(|| format!("failed to parse {path}"))?;

        envy::from_iter(vars).with_context(|| format!("{path} has missing or invalid fields"))
    }
}

fn build_client(cfg: &LlmConfig) -> Result<Client> {
    let endpoint = cfg.llm_endpoint.clone();
    let api_key = cfg.llm_api_key.clone();

    let resolver = ServiceTargetResolver::from_resolver_fn(
        move |target: ServiceTarget| -> Result<ServiceTarget, genai::resolver::Error> {
            Ok(ServiceTarget {
                endpoint: Endpoint::from_owned(endpoint.clone()),
                auth: AuthData::from_single(api_key.clone()),
                model: ModelIden::new(AdapterKind::OpenAI, target.model.model_name),
            })
        },
    );

    Client::builder()
        .with_service_target_resolver(resolver)
        .build()
        .context("failed to build genai Client")
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = LlmConfig::from_dotenv(".env")?;
    let client = build_client(&cfg)?;

    let mut opts = ChatOptions::default();
    if let Some(t) = cfg.llm_temperature {
        opts = opts.with_temperature(t);
    }
    if let Some(m) = cfg.llm_max_tokens {
        opts = opts.with_max_tokens(m);
    }

    let req = ChatRequest::default()
        .with_system("Answer briefly.")
        .append_message(ChatMessage::user("Why is the sky blue?"));

    let res = client
        .exec_chat(&cfg.llm_model, req, Some(&opts))
        .await
        .with_context(|| format!("request to {} ({}) failed", cfg.llm_model, cfg.llm_endpoint))?;

    let answer = res
        .first_text()
        .context("model returned an empty response")?;
    println!("{answer}");
    Ok(())
}
