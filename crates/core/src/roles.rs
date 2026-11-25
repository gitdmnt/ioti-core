//! OWNER: CoreBots. Model roles: a global table (setting `model_roles`) that maps a role name to a model
//! and a reasoning effort, so the orchestrator names a role (`task_create`) instead of a model.
//!
//! Built-in roles: `default`, `slow` (strong and deep), `smol` (cheap and fast), `image` (M8, unused so
//! far). Users may add more. Each field falls back on its own: an unset role (or field) uses `default`,
//! and an unset `default` model uses the caller's fallback (the bot's model).

use std::collections::BTreeMap;

use router::Effort;
use serde::{Deserialize, Serialize};

use crate::Core;

pub const KEY: &str = "model_roles";
pub const DEFAULT: &str = "default";
pub const BUILTIN: [&str; 4] = [DEFAULT, "slow", "smol", "image"];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RoleSpec {
    /// `provider/id`; None = fall back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// None = fall back (and, at the end of the chain, no reasoning request).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

pub type Roles = BTreeMap<String, RoleSpec>;

/// Model and effort a role resolved to.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub model: String,
    pub effort: Option<Effort>,
}

/// The configured table (empty when unset or unreadable).
pub fn load(core: &Core) -> Roles {
    core.db
        .setting::<Roles>(KEY)
        .unwrap_or_else(|e| {
            tracing::warn!("setting {KEY} is invalid: {e:#}");
            None
        })
        .unwrap_or_default()
}

/// Built-in names first, then configured custom ones.
pub fn names(roles: &Roles) -> Vec<String> {
    let mut out: Vec<String> = BUILTIN.iter().map(|s| s.to_string()).collect();
    out.extend(
        roles
            .keys()
            .filter(|k| !BUILTIN.contains(&k.as_str()))
            .cloned(),
    );
    out
}

/// Resolves `role` against `roles`; errors only for an unknown custom name.
pub fn resolve_in(roles: &Roles, role: &str, fallback_model: &str) -> anyhow::Result<Resolved> {
    let spec = roles.get(role);
    anyhow::ensure!(
        spec.is_some() || BUILTIN.contains(&role),
        "unknown role `{role}` (available: {})",
        names(roles).join(", ")
    );
    let def = roles.get(DEFAULT);
    Ok(Resolved {
        model: spec
            .and_then(|s| s.model.clone())
            .or_else(|| def.and_then(|s| s.model.clone()))
            .unwrap_or_else(|| fallback_model.to_string()),
        effort: spec
            .and_then(|s| s.effort)
            .or_else(|| def.and_then(|s| s.effort)),
    })
}

pub fn resolve(core: &Core, role: &str, fallback_model: &str) -> anyhow::Result<Resolved> {
    resolve_in(&load(core), role, fallback_model)
}

/// Model and effort for an internal background call: the role's if its model is in the catalog, else
/// `fallback` with no effort.
pub fn model_for(
    core: &Core,
    role: &str,
    fallback: &router::Model,
) -> (router::Model, Option<Effort>) {
    let fallback_ref = router::model_ref(fallback);
    resolve(core, role, &fallback_ref)
        .ok()
        .and_then(|r| Some((core.catalog.get(&r.model)?, r.effort)))
        .unwrap_or_else(|| (fallback.clone(), None))
}

/// The roles for the `task_create` description, e.g. `smol (openai/gpt-5-mini, low)`. `image` is left
/// out (not a chat role).
pub fn describe(roles: &Roles) -> String {
    names(roles)
        .iter()
        .filter(|n| n.as_str() != "image")
        .map(|n| {
            let r = resolve_in(roles, n, "your model").expect("listed names resolve");
            let effort = r.effort.map_or("default effort", effort_name);
            format!("{n} ({}, {effort})", r.model)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn effort_name(e: Effort) -> &'static str {
    match e {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
    }
}

pub fn parse_effort(s: &str) -> Option<Effort> {
    match s {
        "low" => Some(Effort::Low),
        "medium" => Some(Effort::Medium),
        "high" => Some(Effort::High),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(model: Option<&str>, effort: Option<Effort>) -> RoleSpec {
        RoleSpec {
            model: model.map(Into::into),
            effort,
        }
    }

    #[test]
    fn fallbacks() {
        let mut roles = Roles::new();
        // Nothing configured: the bot's model, no effort.
        let r = resolve_in(&roles, "slow", "a/bot").unwrap();
        assert_eq!(r.model, "a/bot");
        assert_eq!(r.effort, None);
        assert!(resolve_in(&roles, "nope", "a/bot").is_err());

        roles.insert(DEFAULT.into(), spec(Some("a/def"), Some(Effort::Medium)));
        roles.insert("smol".into(), spec(Some("a/mini"), None));
        roles.insert("deep".into(), spec(None, Some(Effort::High)));
        let got = |n| resolve_in(&roles, n, "a/bot").unwrap();
        let want = |m: &str, effort| Resolved {
            model: m.into(),
            effort,
        };
        assert_eq!(got("slow"), want("a/def", Some(Effort::Medium)));
        assert_eq!(got("smol"), want("a/mini", Some(Effort::Medium)));
        assert_eq!(got("deep"), want("a/def", Some(Effort::High)));
        assert_eq!(
            names(&roles),
            ["default", "slow", "smol", "image", "deep"].map(String::from)
        );
        let d = describe(&roles);
        assert!(d.contains("smol (a/mini, medium)"), "{d}");
        assert!(!d.contains("image"), "{d}");
    }
}
