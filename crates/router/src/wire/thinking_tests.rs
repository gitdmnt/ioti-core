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

    // No effort: nothing is sent, sampling stays where the model takes it.
    let b = body(&c, "anthropic/claude-opus-4-6", None);
    assert!(b.get("thinking").is_none() && b.get("output_config").is_none());
    assert_eq!(b["temperature"], 0.5);
}

#[test]
fn sampling_dropped_where_the_model_rejects_it() {
    let c = catalog();
    // Opus 4.7+ and Fable/Mythos 5 reject `temperature` at any setting; omp drops it on every wire.
    for r in [
        "anthropic/claude-opus-4-7",
        "anthropic/claude-opus-4-8",
        "anthropic/claude-fable-5",
        "anthropic/claude-haiku-5-5",
    ] {
        for e in [None, Some(Off)] {
            assert!(body(&c, r, e).get("temperature").is_none(), "{r} {e:?}");
        }
    }
    let (m, compat) = row(&c, "google-vertex/claude-opus-4-7@default");
    let b = anthropic::body(&m, &compat, &ctx(), &opts(None), true);
    assert!(b.get("temperature").is_none());
    // Older Claude keeps it without thinking or with thinking `disabled`.
    for r in [
        "anthropic/claude-opus-4-6",
        "anthropic/claude-sonnet-4-5",
        "anthropic/claude-haiku-4-5",
    ] {
        assert_eq!(body(&c, r, None)["temperature"], 0.5, "{r}");
    }
    assert_eq!(
        body(&c, "anthropic/claude-haiku-4-5", Some(Off))["temperature"],
        0.5
    );
    // The same rule on the other wires: GPT-5 class on Responses and Completions, Opus 4.7 on Bedrock.
    assert!(
        body(&c, "openai/gpt-5.4", None)
            .get("temperature")
            .is_none()
    );
    assert_eq!(body(&c, "openai/gpt-4.1", None)["temperature"], 0.5);
    assert!(
        body(&c, "aimlapi/claude-opus-4-7", None)
            .get("temperature")
            .is_none()
    );
    assert!(
        row(&c, "amazon-bedrock/anthropic.claude-opus-4-7")
            .1
            .no_sampling
    );
    assert!(
        !row(
            &c,
            "amazon-bedrock/anthropic.claude-3-5-haiku-20241022-v1:0"
        )
        .1
        .no_sampling
    );
}

#[test]
fn vertex_claude_sends_no_effort() {
    let c = catalog();
    let vertex = |r: &str, e| {
        let (m, compat) = row(&c, r);
        anthropic::body(&m, &compat, &ctx(), &opts(Some(e)), true)
    };
    // Adaptive Claude on Vertex rawPredict: the `thinking` block without `output_config.effort` at every
    // level (omp #5614); the same model on Anthropic carries the level.
    for e in [Low, Medium, High, Max] {
        let b = vertex("google-vertex/claude-opus-4-6@default", e);
        assert_eq!(b["thinking"], json!({"type": "adaptive"}), "{e:?}");
        assert!(b.get("output_config").is_none(), "{e:?}");
        assert_eq!(b["anthropic_version"], "vertex-2023-10-16");
    }
    assert_eq!(
        body(&c, "anthropic/claude-opus-4-6", Some(High))["output_config"],
        json!({"effort": "high"})
    );
    let b = vertex("google-vertex/claude-opus-4-7@default", Xhigh);
    assert_eq!(
        b["thinking"],
        json!({"type": "adaptive", "display": "summarized"})
    );
    assert!(b.get("output_config").is_none());
    // Budget-effort Opus 4.5 keeps its budget, without the level.
    let b = vertex("google-vertex/claude-opus-4-5@20251101", High);
    assert_eq!(b["thinking"]["type"], "enabled");
    assert!(b.get("output_config").is_none());
}

#[test]
fn kimi_code_speaks_anthropic() {
    use crate::auth::ResolvedAuth;
    let c = catalog();
    // omp sends Kimi Code through its Anthropic-compatible endpoint; K3 takes adaptive thinking with the
    // level as `output_config.effort`, and no sampling while thinking.
    let (m, compat) = row(&c, "kimi-code/k3");
    assert_eq!(m.api, "anthropic-messages");
    for (e, wire) in [(Low, "low"), (High, "high"), (Max, "max")] {
        let b = body(&c, "kimi-code/k3", Some(e));
        assert_eq!(b["model"], "k3");
        assert_eq!(b["thinking"], json!({"type": "adaptive"}), "{e:?}");
        assert_eq!(b["output_config"], json!({"effort": wire}), "{e:?}");
        assert!(b.get("temperature").is_none());
    }
    // Unserved levels clamp down; off runs at the lowest level (K3 always reasons).
    assert_eq!(
        body(&c, "kimi-code/k3.1-pro", Some(Xhigh))["output_config"],
        json!({"effort": "high"})
    );
    let b = body(&c, "kimi-code/k3", Some(Off));
    assert_eq!(b["thinking"], json!({"type": "adaptive"}));
    assert_eq!(b["output_config"], json!({"effort": "low"}));
    // K2.7 Code Highspeed has no effort dial: off is `disabled`, sampling stays.
    let b = body(&c, "kimi-code/kimi-for-coding-highspeed", Some(Off));
    assert_eq!(b["thinking"], json!({"type": "disabled"}));
    assert_eq!(b["temperature"], 0.5);
    // https://api.kimi.com/coding/v1/messages with the key as a bearer token.
    let auth = ResolvedAuth {
        api_key: Some("sk-kimi".into()),
        ..Default::default()
    };
    let ep = super::endpoint::target(&m, &compat, &auth).unwrap();
    assert_eq!(ep.url, "https://api.kimi.com/coding/v1/messages");
    assert_eq!(ep.headers["authorization"], "Bearer sk-kimi");
    assert!(!ep.headers.contains_key("x-api-key"));
    assert!(!ep.vertex_anthropic);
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
    // xAI rejects `reasoning.summary`: the effort alone, and Grok 4, which has no effort dial, no
    // `reasoning` at all.
    assert_eq!(
        body(&c, "xai/grok-3-mini", Some(High))["reasoning"],
        json!({"effort": "high"})
    );
    assert_eq!(
        body(&c, "xai-oauth/grok-4.3", Some(Low))["reasoning"],
        json!({"effort": "low"})
    );
    for e in [None, Some(High)] {
        let b = body(&c, "xai/grok-4", e);
        assert!(b.get("reasoning").is_none(), "{b}");
    }
    assert!(body(&c, "xai/grok-3-mini", None).get("reasoning").is_none());
    // Hosts that return no encrypted reasoning are not asked for it; the rest are.
    for r in [
        "abliteration/abliterated-model",
        "sakana/fugu",
        "opencode-zen/muse-spark-1.3",
    ] {
        for e in [None, Some(Off), Some(High)] {
            assert!(body(&c, r, e).get("include").is_none(), "{r} {e:?}");
        }
    }
    assert_eq!(
        body(&c, "opencode-zen/gpt-5.5", Some(High))["include"],
        json!(["reasoning.encrypted_content"])
    );
    // Other hosts keep the summary.
    assert_eq!(
        body(&c, "openai/gpt-5.4", Some(High))["reasoning"],
        json!({"effort": "high", "summary": "auto"})
    );
    assert!(
        body(&c, "openai/gpt-5.4", None)["reasoning"]
            .get("effort")
            .is_none()
    );
}

#[test]
fn gpt_pro_is_the_base_model_in_pro_mode() {
    let c = catalog();
    let b = body(&c, "openai/gpt-5.6-luna-pro", Some(High));
    assert_eq!(b["model"], "gpt-5.6-luna");
    assert_eq!(
        b["reasoning"],
        json!({"effort": "high", "summary": "auto", "mode": "pro"})
    );
    assert!(b.get("temperature").is_none());
    // `mode` rides along with no effort and with thinking off too.
    assert_eq!(
        body(&c, "openai/gpt-5.6-sol-pro", None)["reasoning"]["mode"],
        "pro"
    );
    assert_eq!(
        body(&c, "openai/gpt-5.6-terra-pro", Some(Off))["reasoning"],
        json!({"effort": "none", "mode": "pro"})
    );
    assert!(
        body(&c, "openai/gpt-5.6-luna", Some(High))["reasoning"]
            .get("mode")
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
    // Qwen 3.8 templates also take the level as `reasoning_effort`: in the template kwargs on NIM/vLLM.
    let b = body(&c, "yolo-auto/qwen3.8-27b", Some(Medium));
    assert_eq!(
        b["chat_template_kwargs"],
        json!({"enable_thinking": true, "reasoning_effort": "medium"})
    );
    assert!(b.get("reasoning_effort").is_none() && b.get("enable_thinking").is_none());
    // It always reasons: off runs at its lowest level.
    assert_eq!(
        body(&c, "yolo-auto/qwen3.8-27b", Some(Off))["chat_template_kwargs"],
        json!({"enable_thinking": true, "reasoning_effort": "minimal"})
    );
    // Alibaba's Qwen 3.8 switches dialect while thinking: the level plus `enable_thinking` (omp
    // `whenThinking`); off is the plain switch.
    let b = body(&c, "alibaba-token-plan/qwen3.8-max", Some(Medium));
    assert_eq!(b["reasoning_effort"], "medium");
    assert_eq!(b["enable_thinking"], true);
    assert!(b.get("chat_template_kwargs").is_none());
    let b = body(&c, "alibaba-token-plan/qwen3.8-max", Some(Off));
    assert_eq!(b["enable_thinking"], false);
    assert!(b.get("reasoning_effort").is_none());
    // The same overlay turns DeepSeek's thinking on next to the level.
    let b = body(&c, "deepseek/deepseek-v4-flash", Some(High));
    assert_eq!(b["thinking"], json!({"type": "enabled"}));
    assert_eq!(b["reasoning_effort"], "high");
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
    // It always reasons: no effort runs at its lowest level, as in omp.
    let b = body(&c, "google/gemini-3-pro-preview", None);
    assert_eq!(
        b["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingLevel": "LOW"})
    );
    let b = body(&c, "google/gemini-2.5-flash", None);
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

// Thinking-off (`Off`): omp 18.22 with `disableReasoning: true` (its `off`), per provider.

#[test]
fn anthropic_off() {
    let c = catalog();
    let off = |r: &str| body(&c, r, Some(Off));
    // Budget and budget-effort Claude: `disabled`, sampling allowed again, no thinking headroom.
    for r in ["anthropic/claude-haiku-4-5", "anthropic/claude-opus-4-5"] {
        let b = off(r);
        assert_eq!(b["thinking"], json!({"type": "disabled"}), "{r}");
        assert!(b.get("output_config").is_none(), "{r}");
        assert_eq!(b["temperature"], 0.5, "{r}");
        assert_eq!(b["max_tokens"], 32_000, "{r}");
    }
    // Adaptive-only Claude cannot switch adaptive thinking off: no `thinking`, the lowest effort.
    let b = off("anthropic/claude-opus-4-7");
    assert!(b.get("thinking").is_none());
    assert_eq!(b["output_config"], json!({"effort": "low"}));
    // On Vertex rawPredict the effort field is dropped (it needs a beta the adapter cannot send).
    let (m, compat) = row(&c, "google-vertex/claude-opus-4-6@default");
    let b = anthropic::body(&m, &compat, &ctx(), &opts(Some(Off)), true);
    assert!(b.get("thinking").is_none() && b.get("output_config").is_none());
    assert_eq!(b["temperature"], 0.5);
    // Sonnet 5.5 rejects `disabled`: `between_tools` is its lowest setting.
    let b = off("anthropic/claude-sonnet-5-5");
    assert_eq!(b["thinking"], json!({"type": "between_tools"}));
    assert!(b.get("temperature").is_none());
    // Haiku 5.5 is adaptive but takes `disabled` (`compat.disabled_thinking`).
    assert_eq!(
        off("anthropic/claude-haiku-5-5")["thinking"],
        json!({"type": "disabled"})
    );
    // MiniMax M3 (adaptive tag only, may think less): `disabled`. M2 always reasons: its lowest level.
    assert_eq!(
        off("minimax/MiniMax-M3")["thinking"],
        json!({"type": "disabled"})
    );
    assert_eq!(
        off("minimax/MiniMax-M2")["thinking"],
        json!({"type": "adaptive"})
    );
    // Z.AI GLM 5.3 always reasons: budget-effort at its lowest level.
    let b = off("zai/glm-5.3");
    assert_eq!(b["thinking"]["budget_tokens"], 4_096);
    assert_eq!(b["output_config"], json!({"effort": "low"}));
}

#[test]
fn completions_off() {
    let c = catalog();
    let off = |r: &str| body(&c, r, Some(Off));
    let only = |b: &Value, key: &str, want: Value| {
        assert_eq!(b[key], want, "{b}");
        for other in [
            "reasoning_effort",
            "thinking",
            "enable_thinking",
            "chat_template_kwargs",
            "reasoning",
            "venice_parameters",
        ] {
            assert!(other == key || b.get(other).is_none(), "{other} in {b}");
        }
    };
    // `lowest-effort`: the lowest served level (or the host's word for it); `none-effort`: `none`.
    only(
        &off("aiand/google/gemma-4-31b-it"),
        "reasoning_effort",
        json!("minimal"),
    );
    only(
        &off("inception/mercury-2"),
        "reasoning_effort",
        json!("instant"),
    );
    only(
        &off("cerebras/qwen-3.8-27b"),
        "reasoning_effort",
        json!("none"),
    );
    // The host switches.
    only(
        &off("aiand/qwen/qwen3.6-27b"),
        "enable_thinking",
        json!(false),
    );
    only(
        &off("nvidia/qwen/qwen3.5-122b-a10b"),
        "chat_template_kwargs",
        json!({"enable_thinking": false}),
    );
    only(
        &off("moonshot/kimi-k2.5"),
        "thinking",
        json!({"type": "disabled"}),
    );
    only(
        &off("deepseek/deepseek-v4-flash"),
        "thinking",
        json!({"type": "disabled"}),
    );
    only(
        &off("openrouter/aion-labs/aion-2.0"),
        "reasoning",
        json!({"enabled": false}),
    );
    // A model without an effort dial can still be switched off.
    only(
        &off("cline-pass/cline-free/nemotron-3.5-super-vl"),
        "reasoning",
        json!({"enabled": false}),
    );
    let venice = c
        .all()
        .into_iter()
        .find(|m| c.compat(m).reasoning_disable_mode.as_deref() == Some("venice-disable-thinking"))
        .expect("a Venice row");
    let b = completions::body(&venice, &c.compat(&venice), &ctx(), &opts(Some(Off)));
    only(&b, "venice_parameters", json!({"disable_thinking": true}));
    // Moonshot Kimi K3 always reasons: its lowest level. (Kimi Code's K3 goes through Anthropic Messages.)
    only(&off("moonshot/kimi-k3"), "reasoning_effort", json!("low"));
    // Off routes to the `off` upstream id.
    let b = off("nanogpt/xiaomi/mimo-v2-flash");
    assert_eq!(b["model"], "xiaomi/mimo-v2-flash");
    assert_eq!(b["reasoning_effort"], "low");
}

#[test]
fn responses_off() {
    let c = catalog();
    let reasoning = |r: &str| body(&c, r, Some(Off)).get("reasoning").cloned();
    // `lowest-effort` and `none-effort` without a summary; Codex keeps it.
    assert_eq!(
        reasoning("bedrock-mantle/openai.gpt-5.4"),
        Some(json!({"effort": "low"}))
    );
    assert_eq!(
        reasoning("github-copilot/gpt-5"),
        Some(json!({"effort": "minimal"}))
    );
    assert_eq!(
        reasoning("openai-codex/gpt-5.6-sol"),
        Some(json!({"effort": "low", "summary": "auto"}))
    );
    // o1 always reasons: its lowest level, as a normal request.
    assert_eq!(
        reasoning("openai/o1"),
        Some(json!({"effort": "minimal", "summary": "auto"}))
    );
    // No dial and no off switch: nothing.
    assert_eq!(reasoning("xai/grok-4"), None);
    let b = body(&c, "xai/grok-4", Some(Off));
    assert_eq!(b["include"], json!(["reasoning.encrypted_content"]));
}

#[test]
fn google_off() {
    let c = catalog();
    let config = |r: &str| {
        body(&c, r, Some(Off))["generationConfig"]
            .get("thinkingConfig")
            .cloned()
    };
    // Budget models: a zero budget, no headroom.
    assert_eq!(
        config("google/gemini-2.5-flash"),
        Some(json!({"includeThoughts": false, "thinkingBudget": 0}))
    );
    assert_eq!(
        body(&c, "google/gemini-2.5-flash", Some(Off))["generationConfig"]["maxOutputTokens"],
        32_000
    );
    // Gemma 4 must be told explicitly (`suppress_when_off`).
    assert_eq!(
        config("google/gemma-4-26b"),
        Some(json!({"includeThoughts": false, "thinkingLevel": "MINIMAL"}))
    );
    // Gemini 3 and 2.5 Pro always reason: their lowest level.
    assert_eq!(
        config("google/gemini-3-pro-preview"),
        Some(json!({"includeThoughts": true, "thinkingLevel": "LOW"}))
    );
    assert_eq!(
        config("google-vertex/gemini-3-flash-preview"),
        Some(json!({"includeThoughts": true, "thinkingLevel": "MINIMAL"}))
    );
    assert_eq!(
        config("google/gemini-2.5-pro"),
        Some(json!({"includeThoughts": true, "thinkingBudget": 128}))
    );
}

#[test]
fn gemini_cli_off() {
    let c = catalog();
    // The `off` upstream id; the Gemini CLI leaves thinkingConfig out unless suppression is required.
    let b = body(&c, "google-gemini-cli/gemini-2.5-flash", Some(Off));
    assert_eq!(b["model"], "gemini-2.5-flash");
    assert!(
        b["request"]["generationConfig"]
            .get("thinkingConfig")
            .is_none()
    );
    let b = body(&c, "google-antigravity/claude-sonnet-4-5", Some(Off));
    assert_eq!(b["model"], "claude-sonnet-4-5");
    // Antigravity Gemini 3 re-applies its default without a config: explicit MINIMAL, `off` id.
    let b = body(&c, "google-antigravity/gemini-3-pro", Some(Off));
    assert_eq!(b["model"], "gemini-3-pro-low");
    assert_eq!(
        b["request"]["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": false, "thinkingLevel": "MINIMAL"})
    );
    let b = body(&c, "google-antigravity/gemini-3.1-pro", Some(Off));
    assert_eq!(
        b["request"]["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": false, "thinkingBudget": 0})
    );
}

#[test]
fn ollama_off() {
    let c = catalog();
    assert_eq!(
        body(&c, "ollama-cloud/deepseek-v3.1:671b", Some(Off))["think"],
        false
    );
    // GLM 5.3 always reasons: its lowest level.
    assert_eq!(body(&c, "ollama-cloud/glm-5.3", Some(Off))["think"], "low");
}

#[test]
fn bedrock_off_sends_no_reasoning() {
    use crate::thinking::Plan;
    let c = catalog();
    let (m, compat) = row(&c, "amazon-bedrock/anthropic.claude-opus-4-7");
    let p = Plan::new(&m, &compat, &opts(Some(Off))).unwrap();
    assert!(p.is_off());
    // Kimi K3 on Bedrock always reasons: its lowest level.
    let (m, compat) = row(&c, "amazon-bedrock/global.moonshotai.kimi-k3");
    let p = Plan::new(&m, &compat, &opts(Some(Off))).unwrap();
    assert_eq!(p.effort, Low);
}

#[test]
fn unset_effort_still_sends_nothing() {
    let c = catalog();
    let b = body(&c, "anthropic/claude-haiku-4-5", None);
    assert!(b.get("thinking").is_none());
    let b = body(&c, "moonshot/kimi-k2.5", None);
    assert!(b.get("thinking").is_none());
    let b = body(&c, "google/gemini-2.5-flash", None);
    assert!(b["generationConfig"].get("thinkingConfig").is_none());
    let b = body(&c, "openrouter/aion-labs/aion-2.0", None);
    assert!(b.get("reasoning").is_none());
}

#[test]
fn unset_effort_runs_mandatory_reasoning_at_its_lowest_level() {
    use crate::thinking::Plan;
    let c = catalog();
    // Models that cannot stop thinking run an effort-less request like `off`: at their default level
    // (omp `normalizeMandatoryReasoningOptions`). Kimi Code K3 as omp sends it:
    for r in [
        "kimi-code/k3",
        "kimi-code/k3.1-pro",
        "kimi-code/kimi-for-coding",
    ] {
        let b = body(&c, r, None);
        assert_eq!(b["thinking"], json!({"type": "adaptive"}), "{r}");
        assert_eq!(b["output_config"], json!({"effort": "low"}), "{r}");
        assert!(b.get("temperature").is_none(), "{r}");
        assert_eq!(b, body(&c, r, Some(Off)), "{r}");
    }
    // The same on the other wires.
    let b = body(&c, "moonshot/kimi-k3", None);
    assert_eq!(b["reasoning_effort"], "low");
    assert!(b.get("thinking").is_none());
    assert_eq!(
        body(&c, "google/gemini-2.5-pro", None)["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingBudget": 128})
    );
    assert_eq!(
        body(&c, "commandcode/google/gemini-3.5-flash", None)["reasoning"],
        json!({"effort": "low", "summary": "auto"})
    );
    assert_eq!(body(&c, "ollama-cloud/glm-5.3", None)["think"], "low");
    let (m, compat) = row(&c, "amazon-bedrock/global.moonshotai.kimi-k3");
    assert_eq!(Plan::new(&m, &compat, &opts(None)).unwrap().effort, Low);
    // MiniMax takes the bare adaptive tag, without sampling.
    let b = body(&c, "minimax/MiniMax-M2.5", None);
    assert_eq!(b["thinking"], json!({"type": "adaptive"}));
    assert!(b.get("temperature").is_none());
    // omp's Synthetic path skips the clamp: nothing, as before.
    let b = body(&c, "synthetic/hf:moonshotai/Kimi-K3", None);
    assert!(b.get("reasoning_effort").is_none());
    assert_eq!(b["temperature"], 0.5);
}

#[test]
fn claude5_thinking_binding() {
    let c = catalog();
    let bind = json!({"prefix_mismatch_behavior": "drop_block"});
    // Prefix-bound Claude 5 lines carry `block_binding` at every level, as omp sends them.
    for r in [
        "anthropic/claude-opus-5-5",
        "anthropic/claude-fable-5-1",
        "anthropic/claude-fable-5-2",
        "anthropic/claude-sonnet-5-5",
        "anthropic/claude-haiku-5-5",
        "cloudflare-ai-gateway/anthropic/claude-fable-5.1",
    ] {
        let b = body(&c, r, Some(High));
        assert_eq!(
            b["thinking"],
            json!({"type": "adaptive", "display": "summarized", "block_binding": bind}),
            "{r}"
        );
        assert_eq!(b["output_config"], json!({"effort": "high"}), "{r}");
    }
    // Adaptive-only thinking-off still runs adaptive thinking: the bare tag carries the binding, next to
    // the lowest effort. Without an effort the same tag goes alone.
    for r in [
        "anthropic/claude-opus-5-5",
        "anthropic/claude-fable-5-1",
        "anthropic/claude-fable-5-2",
    ] {
        let b = body(&c, r, Some(Off));
        assert_eq!(
            b["thinking"],
            json!({"type": "adaptive", "block_binding": bind}),
            "{r}"
        );
        assert_eq!(b["output_config"], json!({"effort": "low"}), "{r}");
        assert!(b.get("temperature").is_none(), "{r}");
        let b = body(&c, r, None);
        assert_eq!(
            b["thinking"],
            json!({"type": "adaptive", "block_binding": bind}),
            "{r}"
        );
        assert!(b.get("output_config").is_none(), "{r}");
    }
    // `between_tools` (Sonnet 5.5) and `disabled` (Haiku 5.5) take no binding; without an effort they
    // send no thinking, rather than an adaptive tag omp's thinking-off would not send.
    assert_eq!(
        body(&c, "anthropic/claude-sonnet-5-5", Some(Off))["thinking"],
        json!({"type": "between_tools"})
    );
    assert_eq!(
        body(&c, "anthropic/claude-haiku-5-5", Some(Off))["thinking"],
        json!({"type": "disabled"})
    );
    for r in ["anthropic/claude-sonnet-5-5", "anthropic/claude-haiku-5-5"] {
        assert!(body(&c, r, None).get("thinking").is_none(), "{r}");
    }

    // Lines without prefix binding (Opus 5, Fable 5) and routes without the controls (Copilot) are as
    // before.
    for r in [
        "anthropic/claude-opus-5",
        "anthropic/claude-fable-5",
        "github-copilot/claude-fable-5.1",
    ] {
        let b = body(&c, r, Some(High));
        assert!(b["thinking"].get("block_binding").is_none(), "{r}");
        assert!(body(&c, r, Some(Off)).get("thinking").is_none(), "{r}");
    }
    // Vertex: the Fable lines bind, the others do not; the effort field stays dropped there.
    let vertex = |r: &str, e: Option<Effort>| {
        let (m, compat) = row(&c, r);
        anthropic::body(&m, &compat, &ctx(), &opts(e), true)
    };
    let b = vertex("google-vertex/claude-fable-5-1@default", Some(Low));
    assert_eq!(
        b["thinking"],
        json!({"type": "adaptive", "display": "summarized", "block_binding": bind})
    );
    assert!(b.get("output_config").is_none());
    assert_eq!(
        vertex("google-vertex/claude-fable-5-2@default", Some(Off))["thinking"],
        json!({"type": "adaptive", "block_binding": bind})
    );
    assert!(
        vertex("google-vertex/claude-opus-5-5@default", Some(Off))
            .get("thinking")
            .is_none()
    );
    assert_eq!(
        vertex("google-vertex/claude-sonnet-5-5@default", Some(Low))["thinking"],
        json!({"type": "adaptive", "display": "summarized"})
    );
}

#[test]
fn thinking_binding_beta_rides_with_the_binding() {
    use std::collections::BTreeMap;
    let c = catalog();
    let beta = anthropic::THINKING_BINDING_BETA;
    // Header: added to what the credential already sends (Claude OAuth betas), once.
    let mut b = body(&c, "anthropic/claude-fable-5-1", Some(High));
    let mut headers =
        BTreeMap::from([("anthropic-beta".to_string(), "oauth-2025-04-20".to_string())]);
    anthropic::add_binding_beta(&mut b, &mut headers, false);
    anthropic::add_binding_beta(&mut b, &mut headers, false);
    assert_eq!(
        headers["anthropic-beta"],
        format!("oauth-2025-04-20,{beta}")
    );
    assert!(b.get("anthropic_beta").is_none());
    let mut headers = BTreeMap::new();
    anthropic::add_binding_beta(&mut b, &mut headers, false);
    assert_eq!(headers["anthropic-beta"], beta);
    // Vertex rawPredict refuses the header: the beta goes in the body.
    let (m, compat) = row(&c, "google-vertex/claude-fable-5-1@default");
    let mut b = anthropic::body(&m, &compat, &ctx(), &opts(Some(Off)), true);
    let mut headers = BTreeMap::new();
    anthropic::add_binding_beta(&mut b, &mut headers, true);
    assert_eq!(b["anthropic_beta"], json!([beta]));
    assert!(headers.is_empty());
    // No binding, no beta.
    let mut b = body(&c, "anthropic/claude-sonnet-5-5", Some(Off));
    let mut headers = BTreeMap::new();
    anthropic::add_binding_beta(&mut b, &mut headers, false);
    assert!(headers.is_empty());
}

#[test]
fn bedrock_claude5_binding_is_not_sent() {
    use crate::thinking::Plan;
    let c = catalog();
    // The catalog marks the Bedrock rows omp binds, but genai writes `additionalModelRequestFields`
    // itself, so the router sends them as before: the named level only (see `bedrock::reasoning`).
    for r in [
        "amazon-bedrock/global.anthropic.claude-fable-5-1",
        "amazon-bedrock/us.anthropic.claude-opus-5-5",
        "amazon-bedrock/anthropic.claude-sonnet-5-5",
        "amazon-bedrock/anthropic.claude-haiku-5-5",
    ] {
        let (m, compat) = row(&c, r);
        assert!(compat.prefix_binding, "{r}");
        let p = Plan::new(&m, &compat, &opts(Some(High))).unwrap();
        let (_, effort) = bedrock::reasoning(&m, &compat, &p, 32_000);
        assert!(
            matches!(effort, Some(genai::chat::ReasoningEffort::High)),
            "{r}"
        );
    }
    let (_, compat) = row(&c, "amazon-bedrock/anthropic.claude-opus-5");
    assert!(!compat.prefix_binding);
}

#[test]
fn hosts_rewrite_the_model_id() {
    let c = catalog();
    let model = |r: &str, e: Option<Effort>| body(&c, r, e)["model"].clone();
    // ClinePass sends its own namespace, at every level and with thinking off.
    for e in [None, Some(Off), Some(High)] {
        assert_eq!(
            model("cline-pass/deepseek-v4-pro", e),
            "cline-pass/deepseek-v4-pro"
        );
    }
    // Free-tier ClinePass ids go as they are.
    assert_eq!(
        model("cline-pass/cline-free/solar-mini4", None),
        "cline-free/solar-mini4"
    );
    // Fireworks: the account path, `p` for a dot between digits; Fast ids and Fire Pass take the routers.
    assert_eq!(
        model("fireworks/glm-5.1", Some(High)),
        "accounts/fireworks/models/glm-5p1"
    );
    assert_eq!(
        model("fireworks/qwen3.8-2.4t-a95b", None),
        "accounts/fireworks/models/qwen3p8-2p4t-a95b"
    );
    assert_eq!(
        model("fireworks/glm-5.2-fast", None),
        "accounts/fireworks/routers/glm-5p2-fast"
    );
    assert_eq!(
        model("firepass/kimi-k3-fast", Some(Off)),
        "accounts/fireworks/routers/kimi-k3-fast"
    );
    // Others are unchanged, and the Anthropic wire never rewrites.
    assert_eq!(model("deepseek/deepseek-v4-pro", None), "deepseek-v4-pro");
    assert_eq!(
        model("cloudflare-ai-gateway/fireworks/ember-1", None),
        "fireworks/ember-1"
    );
}

#[test]
fn copilot_completions_take_no_reasoning_params() {
    let c = catalog();
    // GitHub Copilot's Chat Completions models take no reasoning field at any level, nor without one,
    // although Gemini 2.5 Pro always reasons.
    for r in [
        "github-copilot/gemini-2.5-pro",
        "github-copilot/gemini-3-pro-preview",
        "github-copilot/grok-code-fast-1",
        "github-copilot/raptor-mini",
        "github-copilot/kimi-k3",
    ] {
        for e in [None, Some(Off), Some(Low), Some(High)] {
            let b = body(&c, r, e);
            for k in ["reasoning_effort", "reasoning", "thinking"] {
                assert!(b.get(k).is_none(), "{r} {e:?} {b}");
            }
            assert_eq!(b["temperature"], 0.5, "{r}");
        }
    }
    // Kimi K3 on its own host still gets the level.
    assert_eq!(
        body(&c, "moonshot/kimi-k3", Some(High))["reasoning_effort"],
        "high"
    );
}

#[test]
fn moonshot_k26_keeps_thinking() {
    let c = catalog();
    for e in [Minimal, Low, Medium, High] {
        let b = body(&c, "moonshot/kimi-k2.6", Some(e));
        assert_eq!(b["thinking"], json!({"type": "enabled", "keep": "all"}));
        assert_eq!(b["reasoning_effort"], e.as_str());
    }
    // Off is the plain switch; the other Kimi rows on Moonshot take no `keep`.
    assert_eq!(
        body(&c, "moonshot/kimi-k2.6", Some(Off))["thinking"],
        json!({"type": "disabled"})
    );
    assert_eq!(
        body(&c, "moonshot/kimi-k2.5", Some(High))["thinking"],
        json!({"type": "enabled"})
    );
    // Kimi K2.7 Code has no thinking switch on Moonshot: the level alone.
    for r in [
        "moonshot/kimi-k2.7-code",
        "moonshot/kimi-k2.7-code-highspeed",
    ] {
        let b = body(&c, r, Some(High));
        assert!(b.get("thinking").is_none(), "{r}");
        assert_eq!(b["reasoning_effort"], "high", "{r}");
    }
}
