//! Request bodies per provider for each effort, checked against what omp 18.22 sends for the same
//! bundled rows (captured through pi-ai `onPayload`). `max_tokens` differs by design: the router's
//! default cap is `default_max_tokens`, omp's the model's.

use serde_json::{Value, json};

use super::{anthropic, bedrock, completions, google, ollama, responses};
use crate::catalog::Compat;
use crate::{Catalog, Content, Context, Effort, Message, Model, StreamOptions};

use Effort::*;

fn catalog() -> Catalog {
    let dir = tempfile::tempdir().unwrap();
    Catalog::load(&dir.path().join("custom.json")).unwrap()
}

fn row(c: &Catalog, r: &str) -> (Model, Compat) {
    let m = c.get(r).unwrap_or_else(|| panic!("{r} in catalog"));
    let compat = c.compat(&m);
    (m, compat)
}

fn ctx() -> Context {
    Context {
        system: Vec::new(),
        messages: vec![Message::User {
            content: vec![Content::Text { text: "hi".into() }],
            timestamp: 0,
        }],
        tools: Vec::new(),
    }
}

fn opts(effort: Option<Effort>) -> StreamOptions {
    StreamOptions {
        reasoning: effort,
        temperature: Some(0.5),
        ..Default::default()
    }
}

fn body(c: &Catalog, r: &str, effort: Option<Effort>) -> Value {
    let (m, compat) = row(c, r);
    let o = opts(effort);
    match m.api.as_str() {
        "anthropic-messages" => anthropic::body(&m, &compat, &ctx(), &o, false),
        "openai-completions" | "openrouter" => completions::body(&m, &compat, &ctx(), &o),
        "openai-responses" | "azure-openai-responses" | "openai-codex-responses" => {
            responses::body(&m, &compat, &ctx(), &o)
        }
        "google-generative-ai" | "google-vertex" => google::body(&m, &compat, &ctx(), &o),
        "ollama-chat" => ollama::body(&m, &compat, &ctx(), &o),
        "google-gemini-cli" => crate::gemini_cli::build_request(&m, &compat, &ctx(), &o, "p"),
        api => panic!("no body for {api}"),
    }
}

#[test]
fn anthropic_budget_adaptive_and_budget_effort() {
    let c = catalog();
    // Budget thinking: omp's ladder, headroom on top of the answer cap, summarized display.
    let b = body(&c, "anthropic/claude-haiku-4-5", Some(Medium));
    assert_eq!(
        b["thinking"],
        json!({"type": "enabled", "budget_tokens": 8192, "display": "summarized"})
    );
    assert_eq!(b["max_tokens"], 32_000 + 8_192);
    assert!(b.get("output_config").is_none());
    assert!(b.get("temperature").is_none(), "no sampling while thinking");
    assert_eq!(
        body(&c, "anthropic/claude-haiku-4-5", Some(Xhigh))["thinking"]["budget_tokens"],
        32_768
    );
    // Unserved `max` steps down to `xhigh`.
    assert_eq!(
        body(&c, "anthropic/claude-haiku-4-5", Some(Max))["thinking"]["budget_tokens"],
        32_768
    );
    assert_eq!(
        body(&c, "anthropic/claude-haiku-4-5", Some(Minimal))["thinking"]["budget_tokens"],
        1_024
    );

    // Adaptive: the level as output_config.effort; Opus 4.7 takes `display`.
    let b = body(&c, "anthropic/claude-opus-4-7", Some(Xhigh));
    assert_eq!(
        b["thinking"],
        json!({"type": "adaptive", "display": "summarized"})
    );
    assert_eq!(b["output_config"], json!({"effort": "xhigh"}));
    // `minimal` is not served there: clamped up to the lowest level.
    let b = body(&c, "anthropic/claude-opus-4-7", Some(Minimal));
    assert_eq!(b["output_config"], json!({"effort": "low"}));
    let b = body(&c, "anthropic/claude-opus-4-7", Some(Max));
    assert_eq!(b["output_config"], json!({"effort": "max"}));

    // Opus 4.5: budget thinking plus output_config.effort.
    let b = body(&c, "anthropic/claude-opus-4-5", Some(Xhigh));
    assert_eq!(
        b["thinking"],
        json!({"type": "enabled", "budget_tokens": 32768, "display": "summarized"})
    );
    assert_eq!(b["output_config"], json!({"effort": "xhigh"}));

    // MiniMax maps every level to the adaptive tag alone.
    let b = body(&c, "minimax/MiniMax-M2", Some(High));
    assert_eq!(b["thinking"], json!({"type": "adaptive"}));
    assert!(b.get("output_config").is_none());

    // No effort: nothing is sent, sampling stays.
    let b = body(&c, "anthropic/claude-opus-4-7", None);
    assert!(b.get("thinking").is_none() && b.get("output_config").is_none());
    assert_eq!(b["temperature"], 0.5);
}

#[test]
fn anthropic_budget_leaves_room_for_an_answer() {
    let c = catalog();
    let (mut m, compat) = row(&c, "anthropic/claude-haiku-4-5");
    // A small model cap: the budget shrinks to leave omp's 4,000-token output buffer.
    m.max_tokens = 20_000;
    let b = anthropic::body(&m, &compat, &ctx(), &opts(Some(Xhigh)), false);
    assert_eq!(b["max_tokens"], 20_000);
    assert_eq!(b["thinking"]["budget_tokens"], 16_000);
    // No room at all: sent as thinking-off, as omp does.
    m.max_tokens = 4_500;
    let b = anthropic::body(&m, &compat, &ctx(), &opts(Some(Low)), false);
    assert_eq!(b["thinking"], json!({"type": "disabled"}));
    assert_eq!(b["temperature"], 0.5);
}

#[test]
fn responses_and_codex_effort() {
    let c = catalog();
    let b = body(&c, "openai-codex/gpt-5.6-sol", Some(Xhigh));
    assert_eq!(b["reasoning"]["effort"], "xhigh");
    // gpt-5.4 serves low..xhigh: minimal is clamped up.
    assert_eq!(
        body(&c, "openai/gpt-5.4", Some(Minimal))["reasoning"]["effort"],
        "low"
    );
    assert_eq!(
        body(&c, "openai/gpt-5.4", Some(Max))["reasoning"]["effort"],
        "xhigh"
    );
    // xAI Grok 3 mini: the catalog maps minimal to low on the wire.
    assert_eq!(
        body(&c, "xai/grok-3-mini", Some(Minimal))["reasoning"]["effort"],
        "low"
    );
    // Grok 4 has no effort dial.
    let b = body(&c, "xai/grok-4", Some(High));
    assert!(b["reasoning"].get("effort").is_none(), "{b}");
    assert!(
        body(&c, "openai/gpt-5.4", None)["reasoning"]
            .get("effort")
            .is_none()
    );
}

#[test]
fn completions_dialects() {
    let c = catalog();
    // Plain reasoning_effort, with the host's own word for a level.
    let b = body(&c, "fireworks/ember-1", Some(Minimal));
    assert_eq!(b["reasoning_effort"], "none");
    // Z.AI-style switch plus the level.
    let b = body(&c, "moonshot/kimi-k2.5", Some(High));
    assert_eq!(b["thinking"], json!({"type": "enabled"}));
    assert_eq!(b["reasoning_effort"], "high");
    // Qwen: a top-level switch; the chat-template dialect only inside the template kwargs.
    let b = body(&c, "aimlapi/qwen3-235b-a22b-thinking-2507", Some(High));
    assert_eq!(b["enable_thinking"], true);
    assert!(b.get("reasoning_effort").is_none());
    let b = body(&c, "nvidia/qwen/qwen3.5-122b-a10b", Some(Medium));
    assert_eq!(b["chat_template_kwargs"], json!({"enable_thinking": true}));
    assert!(b.get("enable_thinking").is_none());
    // OpenRouter: the reasoning object.
    let b = body(&c, "openrouter/xiaomi/mimo-v2-flash", Some(Xhigh));
    assert_eq!(b["reasoning"], json!({"effort": "high"}));
    // Levels routed to a separate upstream id, only while thinking.
    let b = body(&c, "nanogpt/x-ai/grok-4.1-fast", Some(High));
    assert_eq!(b["model"], "x-ai/grok-4.1-fast-reasoning");
    let b = body(&c, "nanogpt/x-ai/grok-4.1-fast", None);
    assert_eq!(b["model"], "x-ai/grok-4.1-fast");
    assert!(b.get("reasoning_effort").is_none());
}

#[test]
fn google_level_and_budget() {
    let c = catalog();
    // Budget model: the catalog's budget for the (clamped) level, headroom on top of the cap.
    let b = body(&c, "google/gemini-2.5-flash", Some(Max));
    let g = &b["generationConfig"];
    assert_eq!(
        g["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingBudget": 24576})
    );
    assert_eq!(g["maxOutputTokens"], 32_000 + 24_576);
    // No catalog budget: dynamic.
    let b = body(&c, "google/deep-research-preview-04-2026", Some(High));
    assert_eq!(
        b["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        -1
    );
    // Level model serving low and high only.
    let level = |e| {
        body(&c, "google/gemini-3-pro-preview", Some(e))["generationConfig"]["thinkingConfig"]["thinkingLevel"].clone()
    };
    assert_eq!(level(Xhigh), "HIGH");
    assert_eq!(level(Minimal), "LOW");
    assert_eq!(level(Medium), "LOW");
    let b = body(&c, "google/gemini-3-pro-preview", None);
    assert!(b["generationConfig"].get("thinkingConfig").is_none());
}

#[test]
fn gemini_cli_routes_levels_to_their_ids() {
    let c = catalog();
    let b = body(&c, "google-antigravity/gemini-3-pro", Some(High));
    assert_eq!(b["model"], "gemini-3-pro-high");
    assert_eq!(
        b["request"]["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "HIGH"
    );
    // Antigravity's catalog budgets.
    let b = body(&c, "google-antigravity/gemini-3.1-pro", Some(Low));
    assert_eq!(b["model"], "gemini-3.1-pro-low");
    assert_eq!(
        b["request"]["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        1001
    );
    let b = body(&c, "google-antigravity/gemini-3-pro", None);
    assert_eq!(b["model"], "gemini-3-pro");
}

#[test]
fn ollama_think_levels() {
    let c = catalog();
    assert_eq!(
        body(&c, "ollama-cloud/deepseek-v3.1:671b", Some(Xhigh))["think"],
        "high"
    );
    assert_eq!(
        body(&c, "ollama-cloud/deepseek-v3.1:671b", Some(Max))["think"],
        "max"
    );
    assert_eq!(
        body(&c, "ollama-cloud/deepseek-v3.1:671b", None)["think"],
        false
    );
}

#[test]
fn bedrock_budget_and_named_levels() {
    use crate::thinking::Plan;
    use genai::chat::ReasoningEffort as R;
    let c = catalog();
    let plan = |r: &str, e| {
        let (m, compat) = row(&c, r);
        let p = Plan::new(&m, &compat, &opts(Some(e))).unwrap();
        let (max, effort) = bedrock::reasoning(&m, &compat, &p, 32_000);
        (max, format!("{effort:?}"))
    };
    // Budget Claude: the Bedrock budget for the level.
    assert_eq!(
        plan(
            "amazon-bedrock/au.anthropic.claude-haiku-4-5-20251001-v1:0",
            Medium
        ),
        (32_000, format!("{:?}", Some(R::Budget(8_192))))
    );
    // Adaptive Claude: the named level, its budget as headroom. Bedrock's Opus 4.7 has no xhigh.
    assert_eq!(
        plan("amazon-bedrock/anthropic.claude-opus-4-7", Xhigh),
        (32_000 + 16_384, format!("{:?}", Some(R::High)))
    );
    assert_eq!(
        plan("amazon-bedrock/anthropic.claude-opus-4-7", Max),
        (32_000 + 32_768, format!("{:?}", Some(R::Max)))
    );
}
