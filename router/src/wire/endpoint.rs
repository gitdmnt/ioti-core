//! Endpoint URL and the full header set (model headers, credential headers, native auth) per wire API.

use std::collections::BTreeMap;

use crate::Model;
use crate::auth::ResolvedAuth;
use crate::catalog::Compat;

const ANTHROPIC_VERSION: &str = "2023-06-01";

pub struct Endpoint {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    /// Anthropic Messages served by Vertex `:streamRawPredict` (body without `model`, with `anthropic_version`).
    pub vertex_anthropic: bool,
}

pub fn target(model: &Model, compat: &Compat, auth: &ResolvedAuth) -> Result<Endpoint, String> {
    if super::protocol(&model.api).is_none() {
        return Err(format!("unsupported wire api: {}", model.api));
    }
    let base = auth
        .base_url
        .clone()
        .unwrap_or_else(|| model.base_url.clone());
    let base = substitute_google_placeholders(base.trim_end_matches('/'))?;
    let vertex_anthropic = model.api == "anthropic-messages"
        && (model.provider == "google-vertex"
            || base.contains(":streamRawPredict")
            || base.contains("aiplatform.googleapis.com"));
    let wire_model = compat.request_model_id.as_deref().unwrap_or(&model.id);

    // Header names are case-insensitive; lowercase so credential headers replace model headers.
    let mut headers: BTreeMap<String, String> = model
        .headers
        .iter()
        .chain(&auth.headers)
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect();
    let bearer = auth.bearer.as_ref();
    let key = auth.api_key.as_ref();
    let mut set = |name: &str, value: String| {
        headers.insert(name.into(), value);
    };
    // Native key header, or `Authorization: Bearer` for OAuth tokens.
    let mut auth_header = |key_header: &str| match (bearer, key) {
        (Some(t), _) => set("authorization", format!("Bearer {t}")),
        (None, Some(k)) if key_header == "authorization" => {
            set("authorization", format!("Bearer {k}"))
        }
        (None, Some(k)) => set(key_header, k.clone()),
        (None, None) => {}
    };

    let url = match model.api.as_str() {
        "anthropic-messages" if vertex_anthropic => {
            // Vertex takes a Google OAuth token; the version travels in the body.
            auth_header("authorization");
            if base.contains(":streamRawPredict") {
                base
            } else {
                format!(
                    "{}/publishers/anthropic/models/{wire_model}:streamRawPredict",
                    vertex_prefix(false)?
                )
            }
        }
        "anthropic-messages" => {
            // Kimi Code's Anthropic endpoint takes the key as a bearer token, as omp sends it to every
            // non-Anthropic host. ponytail: other Anthropic-compatible hosts keep `x-api-key`.
            auth_header(if model.provider == "kimi-code" {
                "authorization"
            } else {
                "x-api-key"
            });
            if base.contains(":streamRawPredict") || base.ends_with("/messages") {
                base
            } else if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            }
        }
        "google-generative-ai" => {
            auth_header("x-goog-api-key");
            format!("{base}/models/{wire_model}:streamGenerateContent?alt=sse")
        }
        "google-vertex" => {
            auth_header("x-goog-api-key");
            let prefix = match &auth.base_url {
                Some(_) => base,
                None => vertex_prefix(bearer.is_none() && key.is_some())?,
            };
            format!("{prefix}/publishers/google/models/{wire_model}:streamGenerateContent?alt=sse")
        }
        "azure-openai-responses" => {
            auth_header("api-key");
            let base = if base.is_empty() {
                azure_base_from_env()?
            } else {
                base
            };
            let version = env_first(&["AZURE_OPENAI_API_VERSION"]).unwrap_or_else(|| "v1".into());
            format!("{base}/responses?api-version={version}")
        }
        api => {
            auth_header("authorization");
            match api {
                "openai-responses" => format!("{base}/responses"),
                "openai-codex-responses" if base.ends_with("/codex/responses") => base,
                "openai-codex-responses" if base.ends_with("/codex") => format!("{base}/responses"),
                "openai-codex-responses" => format!("{base}/codex/responses"),
                "ollama-chat" => format!("{base}/api/chat"),
                // Bedrock's URL is built by genai (SigV4); this one is unused.
                _ => format!("{base}/chat/completions"),
            }
        }
    };
    if model.api == "anthropic-messages" && !vertex_anthropic {
        headers
            .entry("anthropic-version".into())
            .or_insert_with(|| ANTHROPIC_VERSION.into());
    }
    headers
        .entry("content-type".into())
        .or_insert_with(|| "application/json".into());
    Ok(Endpoint {
        url,
        headers,
        vertex_anthropic,
    })
}

pub(super) fn env_first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| std::env::var(n).ok().filter(|v| !v.trim().is_empty()))
}

fn vertex_location() -> String {
    env_first(&[
        "GOOGLE_VERTEX_LOCATION",
        "GOOGLE_CLOUD_LOCATION",
        "VERTEX_LOCATION",
    ])
    .unwrap_or_else(|| "global".into())
}

fn vertex_host(location: &str) -> String {
    if location == "global" {
        "aiplatform.googleapis.com".into()
    } else {
        format!("{location}-aiplatform.googleapis.com")
    }
}

fn vertex_project() -> Result<String, String> {
    env_first(&["GOOGLE_CLOUD_PROJECT", "GCP_PROJECT", "GCLOUD_PROJECT"])
        .ok_or_else(|| "Vertex AI requires a project: set GOOGLE_CLOUD_PROJECT".into())
}

/// Catalog Vertex URLs carry `{location}`/`{project}` placeholders.
fn substitute_google_placeholders(base: &str) -> Result<String, String> {
    if !base.contains('{') {
        return Ok(base.to_string());
    }
    let location = vertex_location();
    let mut out = base
        .replace(
            "{location}-aiplatform.googleapis.com",
            &vertex_host(&location),
        )
        .replace("{location}", &location);
    if out.contains("{project}") {
        out = out.replace("{project}", &vertex_project()?);
    }
    Ok(out)
}

/// Vertex URL prefix: API keys use the project-less express endpoint, OAuth tokens the project path.
fn vertex_prefix(api_key: bool) -> Result<String, String> {
    let location = vertex_location();
    let host = vertex_host(&location);
    if api_key {
        return Ok(format!("https://{host}/v1"));
    }
    Ok(format!(
        "https://{host}/v1/projects/{}/locations/{location}",
        vertex_project()?
    ))
}

fn azure_base_from_env() -> Result<String, String> {
    if let Some(base) = env_first(&["AZURE_OPENAI_BASE_URL"]) {
        return Ok(base.trim_end_matches('/').to_string());
    }
    env_first(&["AZURE_OPENAI_RESOURCE_NAME"])
        .map(|r| format!("https://{r}.openai.azure.com/openai/v1"))
        .ok_or_else(|| {
            "Azure OpenAI needs AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME".into()
        })
}
