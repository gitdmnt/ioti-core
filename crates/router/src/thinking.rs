//! OWNER: RouterCore. Reasoning effort per model, after omp (pi-catalog `thinking`, pi-ai `stream.ts`):
//! the levels a model serves, clamping a requested level to them, and the values each wire sends.
//!
//! Bundled rows carry their `Thinking` in `Compat`; custom models (and rows dumped before it existed)
//! get `fallback`: low, medium and high with the API's usual control.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::catalog::Compat;
use crate::{Effort, Model, StreamOptions};

/// How a model's effort reaches the wire (omp `ThinkingControlMode`).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingMode {
    /// A named level (`reasoning_effort`, `reasoning.effort`, Ollama `think`).
    Effort,
    /// A token budget (Anthropic `budget_tokens`, Gemini `thinkingBudget`).
    Budget,
    /// Gemini 3+ `thinkingLevel`.
    GoogleLevel,
    /// Anthropic `thinking.type: adaptive` plus `output_config.effort`.
    AnthropicAdaptive,
    /// Anthropic budget thinking plus `output_config.effort` (Opus 4.5).
    AnthropicBudgetEffort,
}

/// A model's thinking ladder (omp `ThinkingConfig`, the fields the router uses).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Thinking {
    pub mode: ThinkingMode,
    /// Served levels, least to most intensive. Empty: the model reasons but has no effort dial, so no
    /// effort is ever sent.
    #[serde(default)]
    pub efforts: Vec<Effort>,
    /// The catalog's suggested level. Informational: an unset effort still sends nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_level: Option<Effort>,
    /// Level -> provider wire value (identity when absent). An unserved level that maps to a served
    /// one is answered by it when clamping.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_map: BTreeMap<Effort, String>,
    /// Level -> thinking budget in tokens (Gemini budget models, Antigravity).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_budgets: BTreeMap<Effort, i64>,
    /// Level -> upstream model id for collapsed effort-tier variants (`gemini-3-pro-high`, ...).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_routing: BTreeMap<Effort, String>,
    /// Anthropic `thinking.display`: true = adaptive thinking accepts it, false = never send it, unset =
    /// budget thinking sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_display: Option<bool>,
}

/// Anthropic budget per level (omp `ANTHROPIC_THINKING`); also the thinking headroom added on top of
/// `max_tokens` for adaptive thinking.
pub fn anthropic_budget(e: Effort) -> u64 {
    match e {
        Effort::Minimal => 1_024,
        Effort::Low => 4_096,
        Effort::Medium => 8_192,
        Effort::High => 16_384,
        Effort::Xhigh | Effort::Max => 32_768,
    }
}

/// Gemini budget per level when the catalog has none (omp `GOOGLE_THINKING_BUDGETS`).
pub fn google_budget(e: Effort) -> u64 {
    match e {
        Effort::Minimal => 1_024,
        Effort::Low => 4_096,
        Effort::Medium => 8_192,
        Effort::High => 16_384,
        Effort::Xhigh => 24_575,
        Effort::Max => 32_768,
    }
}

/// Bedrock Claude budget per level (omp `BEDROCK_CLAUDE_THINKING`).
pub fn bedrock_budget(e: Effort) -> u64 {
    match e {
        Effort::Minimal => 1_024,
        Effort::Low => 2_048,
        Effort::Medium => 8_192,
        Effort::High | Effort::Xhigh => 16_384,
        Effort::Max => 32_768,
    }
}

/// Output kept after an Anthropic thinking budget (omp `OUTPUT_FALLBACK_BUFFER`).
pub(crate) const ANTHROPIC_OUTPUT_BUFFER: u64 = 4_000;
/// Output kept after a Gemini or Bedrock thinking budget (omp `MIN_OUTPUT_TOKENS`).
pub(crate) const MIN_OUTPUT_TOKENS: u64 = 1_024;

pub(crate) fn gemini_major(model: &Model) -> Option<u32> {
    let rest = model.id.strip_prefix("gemini-")?;
    rest.split(['.', '-']).next()?.parse().ok()
}

/// The ladder for a model the catalog has no thinking data for (custom models): the three levels the
/// router always sent, through the API's usual control.
fn fallback(model: &Model) -> Thinking {
    let mode = match model.api.as_str() {
        "anthropic-messages" | "bedrock-converse-stream" => ThinkingMode::Budget,
        "google-generative-ai" | "google-vertex" | "google-gemini-cli"
            if gemini_major(model).is_some_and(|v| v >= 3) =>
        {
            ThinkingMode::GoogleLevel
        }
        "google-generative-ai" | "google-vertex" | "google-gemini-cli" => ThinkingMode::Budget,
        _ => ThinkingMode::Effort,
    };
    Thinking {
        mode,
        efforts: vec![Effort::Low, Effort::Medium, Effort::High],
        default_level: None,
        effort_map: BTreeMap::new(),
        effort_budgets: BTreeMap::new(),
        effort_routing: BTreeMap::new(),
        supports_display: None,
    }
}

/// The model's thinking ladder; None for models that do not reason.
pub fn thinking(model: &Model, compat: &Compat) -> Option<Thinking> {
    if !model.reasoning {
        return None;
    }
    Some(compat.thinking.clone().unwrap_or_else(|| fallback(model)))
}

/// Levels the model serves (empty when it does not reason or has no effort dial).
pub fn efforts(model: &Model, compat: &Compat) -> Vec<Effort> {
    thinking(model, compat).map_or_else(Vec::new, |t| t.efforts)
}

/// omp `clampThinkingLevelForModel`: a served level is kept; an unserved one follows `effort_map` to a
/// served level that reaches the wire unchanged, else steps down to the nearest lower served level, else
/// takes the lowest one. None when the model does not reason or serves no level.
pub fn clamp(model: &Model, compat: &Compat, requested: Effort) -> Option<Effort> {
    clamp_in(&thinking(model, compat)?, requested)
}

fn clamp_in(t: &Thinking, requested: Effort) -> Option<Effort> {
    let levels = &t.efforts;
    if levels.contains(&requested) {
        return Some(requested);
    }
    if let Some(alias) = t.effort_map.get(&requested).and_then(|s| Effort::parse(s))
        && levels.contains(&alias)
        && t.effort_map
            .get(&alias)
            .is_none_or(|w| w.as_str() == alias.as_str())
    {
        return Some(alias);
    }
    levels
        .iter()
        .copied()
        .take_while(|e| *e <= requested)
        .last()
        .or_else(|| levels.first().copied())
}

/// The effort a request runs at, resolved against the model: the wire layer's single entry point.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Plan {
    pub effort: Effort,
    pub thinking: Thinking,
}

impl Plan {
    /// None when no effort was requested, or the model cannot take one.
    pub fn new(model: &Model, compat: &Compat, opts: &StreamOptions) -> Option<Plan> {
        let requested = opts.reasoning?;
        let thinking = thinking(model, compat)?;
        let effort = clamp_in(&thinking, requested)?;
        Some(Plan { effort, thinking })
    }

    /// OpenAI-style wire value (`reasoning_effort`, `reasoning.effort`): the host's override map, then the
    /// model's, else the level name. May be a host word like `none` or `instant`.
    pub fn wire(&self, compat: &Compat) -> String {
        compat
            .reasoning_effort_map
            .get(&self.effort)
            .or_else(|| self.thinking.effort_map.get(&self.effort))
            .cloned()
            .unwrap_or_else(|| self.effort.as_str().to_string())
    }

    /// Anthropic `output_config.effort`. The API has no `minimal` (sent as `low`); a model mapped to
    /// `adaptive` (MiniMax) takes the adaptive tag alone, so None.
    pub fn anthropic_effort(&self) -> Option<String> {
        let mapped = self
            .thinking
            .effort_map
            .get(&self.effort)
            .map_or(self.effort.as_str(), String::as_str);
        match mapped {
            "adaptive" => None,
            "minimal" => Some("low".into()),
            m => Some(m.into()),
        }
    }

    /// Gemini `thinkingLevel` (omp `mapEffortToGoogleThinkingLevel`). `minimal` becomes LOW when it routes
    /// to the same upstream id as `low` (Antigravity rejects MINIMAL there); `max` is HIGH; `xhigh` is the
    /// lowercase value the Gemini API documents.
    pub fn google_level(&self) -> &'static str {
        match self.effort {
            Effort::Minimal => {
                let r = &self.thinking.effort_routing;
                match (r.get(&Effort::Minimal), r.get(&Effort::Low)) {
                    (Some(a), Some(b)) if a == b => "LOW",
                    _ => "MINIMAL",
                }
            }
            Effort::Low => "LOW",
            Effort::Medium => "MEDIUM",
            Effort::High | Effort::Max => "HIGH",
            Effort::Xhigh => "xhigh",
        }
    }

    /// The catalog's budget for this level, if it has one.
    pub fn catalog_budget(&self) -> Option<i64> {
        self.thinking.effort_budgets.get(&self.effort).copied()
    }

    /// Upstream model id for this level, when the model routes levels to separate ids.
    pub fn routed_model(&self) -> Option<&str> {
        self.thinking
            .effort_routing
            .get(&self.effort)
            .map(String::as_str)
    }
}

/// Model id to send: the level's routed id, then the catalog's request id, then the model id.
pub(crate) fn wire_model_id<'a>(
    model: &'a Model,
    compat: &'a Compat,
    plan: Option<&'a Plan>,
) -> &'a str {
    plan.and_then(Plan::routed_model)
        .or(compat.request_model_id.as_deref())
        .unwrap_or(&model.id)
}

/// omp `maxTokensWithThinkingBudget`: the caller's cap is the answer it wants, so the thinking headroom
/// goes on top, within the model's own cap (0 = unknown, no cap).
pub(crate) fn with_headroom(base: u64, model: &Model, headroom: u64) -> u64 {
    let total = base.saturating_add(headroom);
    match model.max_tokens {
        0 => total,
        cap => total.min(cap),
    }
}

#[cfg(test)]
#[path = "thinking/tests.rs"]
mod tests;
