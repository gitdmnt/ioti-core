use super::*;
use crate::{Catalog, ModelCost};

fn model(api: &str, reasoning: bool) -> Model {
    Model {
        provider: "p".into(),
        id: "m".into(),
        name: "m".into(),
        api: api.into(),
        base_url: String::new(),
        reasoning,
        input: vec!["text".into()],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: 32_000,
        headers: Default::default(),
        kind: None,
    }
}

fn ladder(efforts: &[Effort]) -> Compat {
    Compat {
        thinking: Some(Thinking {
            mode: ThinkingMode::Effort,
            efforts: efforts.to_vec(),
            default_level: None,
            effort_map: BTreeMap::new(),
            effort_budgets: BTreeMap::new(),
            effort_routing: BTreeMap::new(),
            supports_display: None,
            requires_effort: false,
            suppress_when_off: false,
        }),
        ..Default::default()
    }
}

use Effort::*;

#[test]
fn effort_names_round_trip_and_old_values_read() {
    for e in Effort::ALL {
        assert_eq!(Effort::parse(e.as_str()), Some(e));
        assert_eq!(serde_json::to_value(e).unwrap(), e.as_str());
    }
    // Values stored before the ladder grew (roles JSON, tasks.effort).
    let old: Vec<Effort> = serde_json::from_str(r#"["low", "medium", "high"]"#).unwrap();
    assert_eq!(old, [Low, Medium, High]);
    assert_eq!(serde_json::to_string(&Xhigh).unwrap(), r#""xhigh""#);
    assert!(Effort::parse("auto").is_none());
    assert!(Off < Minimal && Minimal < Low && High < Xhigh && Xhigh < Max);
    assert_eq!(Effort::parse("off"), Some(Off));
    assert_eq!(serde_json::from_str::<Effort>(r#""off""#).unwrap(), Off);
}

#[test]
fn clamp_keeps_served_levels_and_steps_down() {
    let m = model("openai-completions", true);
    let c = ladder(&[Low, High, Max]);
    assert_eq!(clamp(&m, &c, High), Some(High));
    // Unserved: the nearest lower served level.
    assert_eq!(clamp(&m, &c, Medium), Some(Low));
    assert_eq!(clamp(&m, &c, Xhigh), Some(High));
    // Nothing lower: the lowest served level.
    assert_eq!(clamp(&m, &c, Minimal), Some(Low));
    // No dial or no reasoning: no effort at all.
    assert_eq!(clamp(&m, &ladder(&[]), High), None);
    assert_eq!(clamp(&model("openai-completions", false), &c, High), None);
}

#[test]
fn clamp_follows_effort_map_to_an_unchanged_served_level() {
    let m = model("openai-responses", true);
    let mut c = ladder(&[Low, High, Max]);
    let t = c.thinking.as_mut().unwrap();
    t.effort_map.insert(Medium, "high".into());
    assert_eq!(clamp(&m, &c, Medium), Some(High));
    // An alias whose target is itself remapped on the wire does not count; step down instead.
    let t = c.thinking.as_mut().unwrap();
    t.effort_map.insert(High, "max".into());
    assert_eq!(clamp(&m, &c, Medium), Some(Low));
}

#[test]
fn off_passes_unless_the_model_always_reasons() {
    let m = model("openai-completions", true);
    let mut c = ladder(&[Low, Medium, High]);
    assert_eq!(clamp(&m, &c, Off), Some(Off));
    assert_eq!(efforts(&m, &c), [Off, Low, Medium, High]);
    // Mandatory reasoning: off runs at the lowest level and is not offered.
    c.thinking.as_mut().unwrap().requires_effort = true;
    assert_eq!(clamp(&m, &c, Off), Some(Low));
    assert_eq!(efforts(&m, &c), [Low, Medium, High]);
    // ... or at the level routed to the model's default id (omp `defaultSupportedEffort`).
    let t = c.thinking.as_mut().unwrap();
    t.effort_routing.insert(Low, "m-low".into());
    t.effort_routing.insert(Medium, "m".into());
    c.request_model_id = Some("m".into());
    assert_eq!(clamp(&m, &c, Off), Some(Medium));
    // An explicit off on the wire keeps it.
    c.thinking.as_mut().unwrap().suppress_when_off = true;
    assert_eq!(clamp(&m, &c, Off), Some(Off));
    assert_eq!(efforts(&m, &c)[0], Off);
    // No reasoning, no plan; no dial, nothing to pick.
    assert_eq!(clamp(&model("openai-completions", false), &c, Off), None);
    assert!(efforts(&m, &ladder(&[])).is_empty());
}

#[test]
fn custom_models_get_the_old_three_levels() {
    let c = Compat::default();
    let m = model("openai-completions", true);
    assert_eq!(efforts(&m, &c), [Off, Low, Medium, High]);
    assert_eq!(clamp(&m, &c, Max), Some(High));
    assert_eq!(clamp(&m, &c, Minimal), Some(Low));
    assert!(efforts(&model("openai-completions", false), &c).is_empty());
    let mut g = model("google-generative-ai", true);
    g.id = "gemini-3-flash".into();
    assert_eq!(thinking(&g, &c).unwrap().mode, ThinkingMode::GoogleLevel);
    g.id = "gemini-2.5-flash".into();
    assert_eq!(thinking(&g, &c).unwrap().mode, ThinkingMode::Budget);
}

#[test]
fn bundled_rows_carry_their_ladder() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = Catalog::load(&dir.path().join("custom.json")).unwrap();
    let get = |r: &str| catalog.get(r).unwrap_or_else(|| panic!("{r} in catalog"));
    let opus = get("anthropic/claude-opus-4-7");
    assert_eq!(catalog.efforts(&opus), [Off, Low, Medium, High, Xhigh, Max]);
    let t = catalog.compat(&opus).thinking.unwrap();
    assert_eq!(t.mode, ThinkingMode::AnthropicAdaptive);
    assert_eq!(t.supports_display, Some(true));
    let haiku = get("anthropic/claude-haiku-4-5");
    assert_eq!(
        catalog.efforts(&haiku),
        [Off, Minimal, Low, Medium, High, Xhigh]
    );
    // Gemini 3 Pro always reasons: no `off`. Antigravity's sends an explicit off instead.
    let pro = catalog.compat(&get("google/gemini-3-pro-preview"));
    assert!(pro.thinking.as_ref().unwrap().requires_effort);
    assert_eq!(
        catalog.efforts(&get("google/gemini-3-pro-preview")),
        [Low, High]
    );
    assert_eq!(
        catalog.efforts(&get("google-antigravity/gemini-3-pro")),
        [Off, Low, High]
    );
    // Reasoning without an effort dial: nothing to pick.
    assert!(catalog.efforts(&get("xai/grok-4")).is_empty());
    let flash = catalog
        .compat(&get("google/gemini-2.5-flash"))
        .thinking
        .unwrap();
    assert_eq!(flash.effort_budgets.get(&High), Some(&24_576));
    let routed = catalog
        .compat(&get("google-antigravity/gemini-3-pro"))
        .thinking
        .unwrap();
    assert_eq!(routed.effort_routing[&High], "gemini-3-pro-high");
    let grok = catalog.compat(&get("xai/grok-3-mini"));
    assert_eq!(
        grok.reasoning_effort_map.get(&Max).map(String::as_str),
        Some("high")
    );
    // A custom model without catalog data falls back to the old ladder.
    let mut custom = haiku.clone();
    custom.provider = "local".into();
    catalog.save_custom(custom.clone()).unwrap();
    assert_eq!(catalog.efforts(&custom), [Off, Low, Medium, High]);
}
