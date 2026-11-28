//! OWNER: CoreBots. Per-bot model roles and their fallback rules.

use std::collections::BTreeMap;

use ioti_router::Effort;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::Core;
use crate::bots::Bot;

/// The global setting roles lived in before they became per bot; migrated into every bot at startup.
pub const LEGACY_KEY: &str = "model_roles";
pub const DEFAULT: &str = "default";
pub const SMOL: &str = "smol";
pub const JUDGE: &str = "judge";
pub const BUILTIN: [&str; 5] = [DEFAULT, "slow", SMOL, "image", JUDGE];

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

/// Decodes the `bots.model_roles` column (NULL or unreadable = empty).
pub fn decode(json: Option<&str>) -> Roles {
    json.and_then(|s| {
        serde_json::from_str(s)
            .inspect_err(|e| tracing::warn!("bots.model_roles is invalid: {e}"))
            .ok()
    })
    .unwrap_or_default()
}

/// Validates the bot's model and a table from the bot editor: trimmed non-empty names, `provider/id` models.
/// Empty built-in entries are dropped. Returns the table and the trimmed bot model.
pub fn normalize(roles: &Roles, bot_model: &str) -> anyhow::Result<(Roles, String)> {
    let model = bot_model.trim().to_string();
    anyhow::ensure!(
        model.contains('/'),
        "model must be `provider/id`, got `{model}`"
    );
    let mut out = Roles::new();
    for (name, spec) in roles {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty(), "role name is empty");
        let mut spec = spec.clone();
        spec.model = spec
            .model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        if let Some(m) = &spec.model {
            anyhow::ensure!(
                m.contains('/'),
                "role `{name}`: model must be `provider/id`, got `{m}`"
            );
        }
        if BUILTIN.contains(&name) && spec == RoleSpec::default() {
            continue;
        }
        out.insert(name.to_string(), spec);
    }
    Ok((out, model))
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

/// Resolves `role` against `roles`, each field on its own: the role's, for `judge` then `smol`'s, then `default`'s
/// (the sub-agents' role), then the bot's own (`bot_model`, `bot_effort`). Errors only for an unknown custom name.
pub fn resolve_in(
    roles: &Roles,
    role: &str,
    bot_model: &str,
    bot_effort: Option<Effort>,
) -> anyhow::Result<Resolved> {
    let spec = roles.get(role);
    anyhow::ensure!(
        spec.is_some() || BUILTIN.contains(&role),
        "unknown role `{role}` (available: {})",
        names(roles).join(", ")
    );
    let smol = (role == JUDGE).then(|| roles.get(SMOL)).flatten();
    let def = roles.get(DEFAULT);
    Ok(Resolved {
        model: spec
            .and_then(|s| s.model.clone())
            .or_else(|| smol.and_then(|s| s.model.clone()))
            .or_else(|| def.and_then(|s| s.model.clone()))
            .unwrap_or_else(|| bot_model.to_string()),
        effort: spec
            .and_then(|s| s.effort)
            .or_else(|| smol.and_then(|s| s.effort))
            .or_else(|| def.and_then(|s| s.effort))
            .or(bot_effort),
    })
}

/// `role` of `bot`.
pub fn for_bot(bot: &Bot, role: &str) -> anyhow::Result<Resolved> {
    resolve_in(&bot.model_roles, role, &bot.model, bot.effort)
}

/// Model and effort for one of the bot's internal background calls: the role's if its model is in the
/// catalog, else `fallback` with no effort.
pub fn model_for(
    core: &Core,
    bot: &Bot,
    role: &str,
    fallback: &ioti_router::Model,
) -> (ioti_router::Model, Option<Effort>) {
    model_in(
        core,
        &bot.model_roles,
        &bot.model,
        bot.effort,
        role,
        fallback,
    )
}

/// `model_for` with `roles`, `model` and `effort` (a turn's `TurnSetup`).
pub fn model_in(
    core: &Core,
    roles: &Roles,
    model: &str,
    effort: Option<Effort>,
    role: &str,
    fallback: &ioti_router::Model,
) -> (ioti_router::Model, Option<Effort>) {
    resolve_in(roles, role, model, effort)
        .ok()
        .and_then(|r| Some((core.catalog.get(&r.model)?, r.effort)))
        .unwrap_or_else(|| (fallback.clone(), None))
}

/// Options for a background call (own prompt, no shared cache) that answers in up to `answer` tokens.
/// With an effort the thinking allowance (the Anthropic budget for the level) is added on top, so reasoning
/// never eats the answer. The router adds headroom itself for Anthropic and Gemini; OpenAI-style hosts
/// count reasoning against the cap and get none, so the allowance stays here.
pub fn background_opts(answer: u32, effort: Option<Effort>) -> ioti_router::StreamOptions {
    let thinking = effort.map_or(0, |e| ioti_router::thinking::anthropic_budget(e) as u32);
    ioti_router::StreamOptions {
        max_tokens: Some(answer + thinking),
        reasoning: effort,
        ..Default::default()
    }
}

/// One-time move of the global setting into every bot that has no table yet (`model_roles IS NULL`),
/// then the setting is deleted. The global `default` model is not copied: the bot's own model was its
/// default role then, and an unset `default` model still falls back to it. Roles that inherited the global default model get it written in, so they keep resolving
/// to the same model.
pub(crate) fn migrate_legacy(conn: &Connection) -> anyhow::Result<()> {
    let Some(json) = conn
        .query_row(
            "SELECT value FROM settings WHERE key = ?1",
            [LEGACY_KEY],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(());
    };
    let mut global: Roles = serde_json::from_str(&json).unwrap_or_else(|e| {
        tracing::warn!("setting {LEGACY_KEY} is invalid, dropped: {e}");
        Roles::new()
    });
    let global_default = global.get_mut(DEFAULT).and_then(|d| d.model.take());
    let bots: Vec<(i64, String)> = {
        let mut st = conn.prepare("SELECT id, model FROM bots WHERE model_roles IS NULL")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (id, bot_model) in bots {
        let mut roles = global.clone();
        if let Some(gm) = global_default.as_ref().filter(|gm| **gm != bot_model) {
            for b in ["slow", SMOL, "image"] {
                roles.entry(b.to_string()).or_default();
            }
            for (name, spec) in roles.iter_mut() {
                if name != DEFAULT && spec.model.is_none() {
                    spec.model = Some(gm.clone());
                }
            }
        }
        conn.execute(
            "UPDATE bots SET model_roles = ?2 WHERE id = ?1",
            rusqlite::params![id, serde_json::to_string(&roles)?],
        )?;
    }
    conn.execute("DELETE FROM settings WHERE key = ?1", [LEGACY_KEY])?;
    Ok(())
}

/// The bot's own effort leaves the `default` role, which becomes the sub-agents' only: the role's effort was
/// both the conversation's and the sub-agents', so it is copied into the new `bots.effort` and both stay as they
/// were. Runs once, when it adds the column (a new database has it from its `CREATE`).
pub(crate) fn migrate_own_effort(conn: &Connection) -> anyhow::Result<()> {
    if crate::db::has_column(conn, "bots", "effort")? {
        return Ok(());
    }
    conn.execute_batch("ALTER TABLE bots ADD COLUMN effort TEXT")?;
    let bots: Vec<(i64, Option<String>)> = {
        let mut st = conn.prepare("SELECT id, model_roles FROM bots")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (id, json) in bots {
        if let Some(e) = decode(json.as_deref()).get(DEFAULT).and_then(|s| s.effort) {
            conn.execute(
                "UPDATE bots SET effort = ?2 WHERE id = ?1",
                rusqlite::params![id, e.as_str()],
            )?;
        }
    }
    Ok(())
}

/// Role descriptions for task creation.
pub fn describe(roles: &Roles, bot_model: &str, bot_effort: Option<Effort>) -> String {
    names(roles)
        .iter()
        .filter(|n| n.as_str() != "image" && n.as_str() != JUDGE)
        .map(|n| {
            let r = resolve_in(roles, n, bot_model, bot_effort).expect("listed names resolve");
            let effort = r.effort.map_or("default effort", effort_name);
            format!("{n} ({}, {effort})", r.model)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

pub fn effort_name(e: Effort) -> &'static str {
    e.as_str()
}

pub fn parse_effort(s: &str) -> Option<Effort> {
    Effort::parse(s)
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
    fn stored_efforts_read_back() {
        // Tables saved when only low, medium and high existed, and the levels added later.
        let roles = decode(Some(
            r#"{"default":{"effort":"high"},"smol":{"model":"a/b","effort":"low"},"slow":{"effort":"medium"},"x":{"effort":"xhigh"},"y":{"effort":"off"}}"#,
        ));
        let effort = |n: &str| roles[n].effort;
        assert_eq!(effort("default"), Some(Effort::High));
        assert_eq!(effort("smol"), Some(Effort::Low));
        assert_eq!(effort("slow"), Some(Effort::Medium));
        assert_eq!(effort("x"), Some(Effort::Xhigh));
        // `off` (thinking turned off) is kept apart from an unset effort.
        assert_eq!(effort("y"), Some(Effort::Off));
        let json = serde_json::to_string(&roles).unwrap();
        assert!(json.contains(r#""effort":"xhigh""#), "{json}");
        assert!(json.contains(r#""y":{"effort":"off"}"#), "{json}");
        assert_eq!(decode(Some(&json)), roles);
        assert_eq!(
            background_opts(500, Some(Effort::Off)).max_tokens,
            Some(500)
        );
        // `tasks.effort` text.
        for s in ["off", "minimal", "low", "medium", "high", "xhigh", "max"] {
            assert_eq!(parse_effort(s).map(effort_name), Some(s));
        }
        assert_eq!(parse_effort("auto"), None);
    }

    #[test]
    fn fallbacks() {
        let mut roles = Roles::new();
        // Nothing configured: the bot's own model and effort, `default` included.
        let r = resolve_in(&roles, "slow", "a/bot", None).unwrap();
        assert_eq!(r.model, "a/bot");
        assert_eq!(r.effort, None);
        let own = |n| resolve_in(&Roles::new(), n, "a/bot", Some(Effort::Xhigh)).unwrap();
        assert_eq!(own(DEFAULT).effort, Some(Effort::Xhigh));
        assert_eq!(own(JUDGE).effort, Some(Effort::Xhigh));
        assert!(resolve_in(&roles, "nope", "a/bot", None).is_err());

        roles.insert(DEFAULT.into(), spec(Some("a/def"), Some(Effort::Medium)));
        roles.insert("smol".into(), spec(Some("a/mini"), None));
        roles.insert("deep".into(), spec(None, Some(Effort::High)));
        roles.insert("slow".into(), spec(Some("  "), None));
        // The default role keeps its model apart from the bot's; empty built-ins are dropped.
        let (roles, bot_model) = normalize(&roles, " a/bot ").unwrap();
        assert_eq!(bot_model, "a/bot");
        assert_eq!(roles[DEFAULT], spec(Some("a/def"), Some(Effort::Medium)));
        assert!(!roles.contains_key("slow"));
        let got = |n| resolve_in(&roles, n, &bot_model, Some(Effort::Low)).unwrap();
        let want = |m: &str, effort| Resolved {
            model: m.into(),
            effort,
        };
        assert_eq!(got(DEFAULT), want("a/def", Some(Effort::Medium)));
        assert_eq!(got("slow"), want("a/def", Some(Effort::Medium)));
        assert_eq!(got("smol"), want("a/mini", Some(Effort::Medium)));
        assert_eq!(got("deep"), want("a/def", Some(Effort::High)));
        assert_eq!(
            names(&roles),
            ["default", "slow", "smol", "image", "judge", "deep"].map(String::from)
        );
        let d = describe(&roles, &bot_model, Some(Effort::Low));
        assert!(d.contains("default (a/def, medium)"), "{d}");
        assert!(d.contains("smol (a/mini, medium)"), "{d}");
        assert!(!d.contains("image"), "{d}");

        let bad = |name: &str, model: &str| {
            let t = Roles::from([(name.to_string(), spec(Some(model), None))]);
            normalize(&t, "a/bot").is_err()
        };
        assert!(bad(" ", "a/m"));
        assert!(bad("x", "nomodel"));
        assert!(bad(DEFAULT, "nomodel"));
        assert!(normalize(&Roles::new(), "nomodel").is_err());
    }

    #[test]
    fn judge_inherits_each_field_from_smol_then_default() {
        let mut roles = Roles::new();
        assert_eq!(
            resolve_in(&roles, JUDGE, "a/bot", None).unwrap(),
            Resolved {
                model: "a/bot".into(),
                effort: None
            }
        );
        roles.insert(DEFAULT.into(), spec(None, Some(Effort::High)));
        roles.insert(SMOL.into(), spec(Some("a/smol"), Some(Effort::Low)));
        assert_eq!(
            resolve_in(&roles, JUDGE, "a/bot", None).unwrap(),
            Resolved {
                model: "a/smol".into(),
                effort: Some(Effort::Low)
            }
        );
        roles.insert(JUDGE.into(), spec(Some("a/judge"), None));
        assert_eq!(
            resolve_in(&roles, JUDGE, "a/bot", None).unwrap(),
            Resolved {
                model: "a/judge".into(),
                effort: Some(Effort::Low)
            }
        );
        roles.get_mut(SMOL).unwrap().effort = None;
        assert_eq!(
            resolve_in(&roles, JUDGE, "a/bot", None).unwrap().effort,
            Some(Effort::High)
        );
        assert!(!describe(&roles, "a/bot", None).contains("judge"));
    }

    #[test]
    fn migrates_the_global_setting_into_each_bot() {
        let db = crate::db::Db::open_in_memory().unwrap();
        db.with(|c| {
            c.execute_batch(
                r#"INSERT INTO bots(name, model, created_at) VALUES ('same', 'a/opus', 0), ('other', 'a/sonnet', 0);
                   INSERT INTO settings(key, value) VALUES ('model_roles',
                     '{"default":{"model":"a/opus","effort":"medium"},"slow":{"effort":"low"},"smol":{"model":"a/mini"}}');"#,
            )?;
            migrate_legacy(c)?;
            // Idempotent once the setting is gone.
            migrate_legacy(c)?;
            let rows: Vec<(String, String)> = c
                .prepare("SELECT name, model_roles FROM bots ORDER BY id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let roles = |i: usize| decode(Some(&rows[i].1));
            let same = roles(0);
            assert_eq!(same[DEFAULT], spec(None, Some(Effort::Medium)));
            assert_eq!(resolve_in(&same, "slow", "a/opus", None).unwrap().model, "a/opus");
            assert!(!same.contains_key("image"));
            // A bot on another model keeps the global default model for roles that inherited it.
            let other = roles(1);
            assert_eq!(other["slow"], spec(Some("a/opus"), Some(Effort::Low)));
            assert_eq!(other["smol"], spec(Some("a/mini"), None));
            assert_eq!(other["image"], spec(Some("a/opus"), None));
            assert_eq!(resolve_in(&other, DEFAULT, "a/sonnet", None).unwrap().model, "a/sonnet");
            let left: i64 = c.query_row(
                "SELECT COUNT(*) FROM settings WHERE key = 'model_roles'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(left, 0);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn own_effort_is_copied_out_of_the_default_role_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ioti.db");
        let rows = |db: &crate::db::Db, effort: &str| {
            db.with(|c| {
                Ok(c.prepare(&format!(
                    "SELECT model, {effort}, model_roles FROM bots ORDER BY id"
                ))?
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .unwrap()
        };
        let before = {
            let db = crate::db::Db::open(&path).unwrap();
            db.with(|c| {
                // A database from before `bots.effort`.
                c.execute_batch(
                    r#"ALTER TABLE bots DROP COLUMN effort;
                       INSERT INTO bots(name, model, created_at, model_roles) VALUES
                         ('high', 'a/opus', 0, '{"default":{"effort":"high"},"smol":{"model":"a/mini","effort":"low"}}'),
                         ('none', 'a/opus', 0, '{"slow":{"effort":"medium"}}'),
                         ('null', 'a/opus', 0, NULL);"#,
                )?;
                Ok(())
            })
            .unwrap();
            rows(&db, "NULL")
                .into_iter()
                .map(|(m, _, r)| {
                    let r = decode(r.as_deref());
                    // Before, the conversation ran on the bot's model with the default role's effort.
                    let own = Resolved {
                        model: m.clone(),
                        effort: r.get(DEFAULT).and_then(|s| s.effort),
                    };
                    let subs: Vec<_> = [DEFAULT, "slow", SMOL, JUDGE]
                        .map(|n| resolve_in(&r, n, &m, None).unwrap())
                        .into();
                    (own, subs)
                })
                .collect::<Vec<_>>()
        };
        let db = crate::db::Db::open(&path).unwrap();
        let after = rows(&db, "effort");
        assert_eq!(after[0].1.as_deref(), Some("high"));
        assert_eq!(after[1].1, None);
        assert_eq!(after[2].1, None);
        for ((own, subs), (m, effort, r)) in before.iter().zip(&after) {
            let effort = effort.as_deref().and_then(parse_effort);
            assert_eq!(
                own,
                &Resolved {
                    model: m.clone(),
                    effort
                }
            );
            let r = decode(r.as_deref());
            let now: Vec<_> = [DEFAULT, "slow", SMOL, JUDGE]
                .map(|n| resolve_in(&r, n, m, effort).unwrap())
                .into();
            assert_eq!(subs, &now);
        }
        // Once: a later start keeps an effort set since.
        db.with(|c| Ok(c.execute_batch("UPDATE bots SET effort = 'low' WHERE name = 'high'")?))
            .unwrap();
        drop(db);
        let db = crate::db::Db::open(&path).unwrap();
        assert_eq!(rows(&db, "effort")[0].1.as_deref(), Some("low"));
    }
}
