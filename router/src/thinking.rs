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
    /// Level -> upstream model id for collapsed effort-tier variants (`gemini-3-pro-high`, ...). The
    /// `off` key is the id a thinking-off request goes to.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_routing: BTreeMap<Effort, String>,
    /// Anthropic `thinking.display`: true = adaptive thinking accepts it, false = never send it, unset =
    /// budget thinking sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_display: Option<bool>,
    /// Reasoning is mandatory upstream (omp `requiresEffort`): `off` runs at the default level instead,
    /// unless `suppress_when_off` gives an explicit off on the wire.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_effort: bool,
    /// `off` must be sent explicitly (Gemini `thinkingLevel: MINIMAL` or `thinkingBudget: 0`), since the
    /// upstream applies its own default when the config is absent (omp `suppressWhenOff`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suppress_when_off: bool,
}

impl Thinking {
    /// Whether `off` reaches the wire as off rather than as the lowest level.
    pub fn can_turn_off(&self) -> bool {
        !self.requires_effort || self.suppress_when_off
    }

    /// Every level maps to the bare `adaptive` tag (MiniMax): thinking is driven by the tag alone, not
    /// by `output_config.effort` (omp `usesAdaptiveThinkingTagOnly`).
    pub fn adaptive_tag_only(&self) -> bool {
        self.mode == ThinkingMode::AnthropicAdaptive
            && !self.efforts.is_empty()
            && self
                .efforts
                .iter()
                .all(|e| self.effort_map.get(e).is_some_and(|w| w == "adaptive"))
    }
}

/// Anthropic budget per level (omp `ANTHROPIC_THINKING`); also the thinking headroom added on top of
/// `max_tokens` for adaptive thinking.
pub fn anthropic_budget(e: Effort) -> u64 {
    match e {
        Effort::Off => 0,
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
        Effort::Off => 0,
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
        Effort::Off => 0,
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
    let cli = model.provider == "antigravity-cli";
    let mut efforts = vec![Effort::Low, Effort::Medium, Effort::High];
    if cli && matches!(model.id.as_str(), "gemini-4-hydrogen" | "gemini-4-neon") {
        efforts.push(Effort::Xhigh);
    }
    Thinking {
        mode,
        efforts,
        default_level: cli.then_some(if model.id == "gemini-4-neon" {
            Effort::High
        } else {
            Effort::Medium
        }),
        effort_map: BTreeMap::new(),
        effort_budgets: BTreeMap::new(),
        effort_routing: BTreeMap::new(),
        supports_display: None,
        requires_effort: cli,
        suppress_when_off: false,
    }
}

/// The model's thinking ladder; None for models that do not reason.
pub fn thinking(model: &Model, compat: &Compat) -> Option<Thinking> {
    if !model.reasoning {
        return None;
    }
    Some(compat.thinking.clone().unwrap_or_else(|| fallback(model)))
}

/// Levels the model serves (empty when it does not reason or has no effort dial), with `off` first when
/// the model can stop thinking. Models that always reason (`requires_effort`) do not list `off`.
// ponytail: a model without an effort dial lists nothing, not even `off`, though a few hosts (Cline,
// OpenRouter switches) could take an explicit off there.
pub fn efforts(model: &Model, compat: &Compat) -> Vec<Effort> {
    let Some(t) = thinking(model, compat) else {
        return Vec::new();
    };
    if t.efforts.is_empty() || !t.can_turn_off() {
        return t.efforts;
    }
    std::iter::once(Effort::Off).chain(t.efforts).collect()
}

/// omp `clampThinkingLevelForModel`: a served level is kept; an unserved one follows `effort_map` to a
/// served level that reaches the wire unchanged, else steps down to the nearest lower served level, else
/// takes the lowest one. `off` stays `off`, except on a model that always reasons, where it becomes the
/// model's default level (omp `normalizeMandatoryReasoningOptions`). None when the model does not reason
/// or (for a level) serves none.
pub fn clamp(model: &Model, compat: &Compat, requested: Effort) -> Option<Effort> {
    clamp_in(&thinking(model, compat)?, compat, requested)
}

fn clamp_in(t: &Thinking, compat: &Compat, requested: Effort) -> Option<Effort> {
    if requested == Effort::Off {
        return match t.can_turn_off() {
            true => Some(Effort::Off),
            false => Some(default_supported(t, compat).unwrap_or(Effort::Off)),
        };
    }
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

/// omp `defaultSupportedEffort`: the level routed to the model's default request id, else the lowest.
fn default_supported(t: &Thinking, compat: &Compat) -> Option<Effort> {
    let default_id = compat.request_model_id.as_deref();
    t.efforts
        .iter()
        .copied()
        .find(|e| default_id.is_some() && t.effort_routing.get(e).map(String::as_str) == default_id)
        .or_else(|| t.efforts.first().copied())
}

/// The effort a request runs at, resolved against the model: the wire layer's single entry point. An
/// `Off` effort means: send the API's explicit thinking-off (`Plan::is_off`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Plan {
    pub effort: Effort,
    pub thinking: Thinking,
}

impl Plan {
    /// None when the model cannot take an effort, or none was requested and the model can do without
    /// one. A model that always reasons runs an effort-less request at its default level, as it does
    /// `off` (omp `normalizeMandatoryReasoningOptions`).
    pub fn new(model: &Model, compat: &Compat, opts: &StreamOptions) -> Option<Plan> {
        let thinking = thinking(model, compat)?;
        let effort = match opts.reasoning {
            Some(requested) => clamp_in(&thinking, compat, requested)?,
            // omp's Synthetic path (`streamSynthetic`) skips the clamp, so these rows send nothing.
            None if !thinking.can_turn_off() && model.provider != "synthetic" => {
                default_supported(&thinking, compat)?
            }
            None => return None,
        };
        Some(Plan { effort, thinking })
    }

    /// Thinking is to be turned off explicitly.
    pub fn is_off(&self) -> bool {
        self.effort == Effort::Off
    }

    /// The same request with thinking turned off: for a level that leaves no room for an answer, which
    /// omp sends as thinking-off too.
    pub fn off(&self) -> Plan {
        Plan {
            effort: Effort::Off,
            thinking: self.thinking.clone(),
        }
    }

    /// The level a thinking-off request runs at when the API has no off switch: the lowest served level,
    /// mapped like any other (omp `lowest-effort` disable mode). None without a ladder.
    pub fn lowest(&self) -> Option<Plan> {
        Some(Plan {
            effort: *self.thinking.efforts.first()?,
            thinking: self.thinking.clone(),
        })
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

    /// OpenAI-style effort a thinking-off request sends instead of a switch (omp `lowest-effort` and
    /// `none-effort` disable modes): the lowest level's wire value, or `none`.
    pub fn off_effort(&self, compat: &Compat) -> Option<String> {
        match compat.reasoning_disable_mode.as_deref()? {
            "lowest-effort" => self.lowest().map(|p| p.wire(compat)),
            "none-effort" => Some("none".into()),
            _ => None,
        }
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
            // The explicit off of `suppress_when_off` models.
            Effort::Off => "MINIMAL",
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

/// Gemini `thinkingConfig` for thinking-off (omp `resolveGoogleThinkingOff`, the Gemini CLI `suppress`):
/// budget models take `thinkingBudget: 0`, level models `thinkingLevel: MINIMAL` only when the upstream
/// would otherwise apply its own default (`suppress_when_off`); otherwise nothing. `explicit_budget`: the
/// API takes the budget zero without `suppress_when_off` (the Gemini API does, the Gemini CLI does not).
pub(crate) fn google_off(t: &Thinking, explicit_budget: bool) -> Option<serde_json::Value> {
    use serde_json::json;
    match t.mode {
        ThinkingMode::Budget if (explicit_budget && !t.requires_effort) || t.suppress_when_off => {
            Some(json!({"includeThoughts": false, "thinkingBudget": 0}))
        }
        ThinkingMode::GoogleLevel if t.suppress_when_off => {
            Some(json!({"includeThoughts": false, "thinkingLevel": "MINIMAL"}))
        }
        _ => None,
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
