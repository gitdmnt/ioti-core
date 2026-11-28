//! Tool lists (design-crate-split 5.4): a scope may hold the names of the tools it allows (`tool_lists`). A turn's
//! tools are those every scope it sees for its tools (`scopes::visible(.., Use::Tools)`) allows: the lists meet, and
//! a scope without one takes nothing away; an empty one allows nothing. Lists of one `group` (a speaker's roles)
//! are joined first, then meet the others.

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};

use crate::Core;
use crate::scopes::{self, ScopeRef, Use};
use crate::tools::Turn;

/// The tool names a turn may have; None: no limit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Allowed(pub Option<BTreeSet<String>>);

impl Allowed {
    pub fn permits(&self, name: &str) -> bool {
        self.0.as_ref().is_none_or(|a| a.contains(name))
    }

    /// Takes away what `list` does not name (None: nothing).
    fn meet(&mut self, list: Option<BTreeSet<String>>) {
        let Some(list) = list else { return };
        self.0 = Some(match self.0.take() {
            Some(a) => a.intersection(&list).cloned().collect(),
            None => list,
        });
    }
}

/// The scope's list; None: it has none.
pub fn get(core: &Core, scope: ScopeRef) -> anyhow::Result<Option<Vec<String>>> {
    let json: Option<String> = core.db.with(|c| {
        Ok(c.query_row(
            "SELECT tools FROM tool_lists WHERE scope_kind = ?1 AND scope_id = ?2",
            params![scope.kind, scope.id],
            |r| r.get(0),
        )
        .optional()?)
    })?;
    Ok(json.map(|j| serde_json::from_str(&j)).transpose()?)
}

/// Writes the scope's list (None: no limit). The tools are part of the prompt cache key, so every conversation whose
/// tool definitions see the scope starts a new epoch, which renders its prefix again too (design-thread-unification
/// 3.4.3); the history stays. A speaker's or a role's list is not in the definitions (5.4.3) and starts none.
pub fn set(core: &Core, scope: ScopeRef, names: Option<&[String]>) -> anyhow::Result<()> {
    let want = names.map(list_json).transpose()?;
    let now = get(core, scope)?.map(|t| list_json(&t)).transpose()?;
    if want == now {
        return Ok(());
    }
    core.db.with(|c| {
        match &want {
            Some(list) => c.execute(
                "INSERT INTO tool_lists(scope_kind, scope_id, tools) VALUES (?1, ?2, ?3)
                 ON CONFLICT(scope_kind, scope_id) DO UPDATE SET tools = excluded.tools",
                params![scope.kind, scope.id, list],
            )?,
            None => c.execute(
                "DELETE FROM tool_lists WHERE scope_kind = ?1 AND scope_id = ?2",
                params![scope.kind, scope.id],
            )?,
        };
        Ok(())
    })?;
    let Some(kind) = core.scopes.get(scope.kind) else {
        return Ok(());
    };
    for thread_id in core.conversations()? {
        let channel = crate::thread::channel(core, thread_id)?;
        let seen = kind.visible(
            core,
            &crate::turns::turn_of(thread_id, channel.as_ref()),
            Use::Tools,
        )?;
        if seen.iter().any(|v| v.id == scope.id) {
            crate::thread::bump_epoch(core, thread_id)?;
        }
    }
    Ok(())
}

/// What `turn` may have: the lists of the scopes it sees for its tools, met (5.4.1).
pub fn allowed(core: &Core, turn: &Turn<'_>) -> anyhow::Result<Allowed> {
    Ok(narrowing(core, turn)?.0)
}

/// A scope and its list.
pub type Listed = (ScopeRef, Vec<String>);

/// `allowed`, and the scopes with a list that it met (for `/tool`), in section order.
pub fn narrowing(core: &Core, turn: &Turn<'_>) -> anyhow::Result<(Allowed, Vec<Listed>)> {
    let mut out = Allowed::default();
    let mut by = Vec::new();
    // A group's lists joined; None once one of them has no list.
    let mut groups: Vec<(i64, Option<BTreeSet<String>>)> = Vec::new();
    for (scope, v) in scopes::visible(core, turn, Use::Tools)? {
        let list = get(core, scope)?;
        if let Some(l) = &list {
            by.push((scope, l.clone()));
        }
        let list = list.map(|l| l.into_iter().collect::<BTreeSet<_>>());
        match v.group {
            None => out.meet(list),
            Some(g) => match groups.iter_mut().find(|(id, _)| *id == g) {
                Some((_, joined)) => {
                    *joined = joined.take().zip(list).map(|(mut a, b)| {
                        a.extend(b);
                        a
                    });
                }
                None => groups.push((g, list)),
            },
        }
    }
    for (_, joined) in groups {
        out.meet(joined);
    }
    Ok((out, by))
}

/// The names sorted and once each, as JSON.
pub(crate) fn list_json(names: &[String]) -> anyhow::Result<String> {
    let mut names = names.to_vec();
    names.sort();
    names.dedup();
    Ok(serde_json::to_string(&names)?)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::agent::testutil;
    use crate::scopes::{ScopeKind, Section, Visible};
    use crate::thread;

    /// A role kind like `discord_role` (5.4.2): each speaker's roles, grouped by the speaker. Speaker 7 has
    /// roles 1 and 2, speaker 9 has role 1 and 3.
    struct Roles;

    impl ScopeKind for Roles {
        fn name(&self) -> &'static str {
            "test_role"
        }

        fn visible(&self, _: &Core, turn: &Turn<'_>, use_: Use) -> anyhow::Result<Vec<Visible>> {
            if use_ != Use::Tools {
                return Ok(Vec::new());
            }
            Ok(turn
                .speakers
                .iter()
                .flat_map(|&s| {
                    let roles: &[i64] = if s == 7 { &[1, 2] } else { &[1, 3] };
                    roles.iter().map(move |&r| Visible {
                        group: Some(s),
                        ..Visible::new(r, format!("role {r}"))
                    })
                })
                .collect())
        }

        fn section(&self) -> Section {
            Section {
                order: 45,
                heading: "a role",
                prefix: false,
            }
        }
    }

    /// A kind like the ioti app's `bot`: the threads of `.0` see the id paired with theirs.
    struct Bots(Vec<(i64, i64)>);

    impl ScopeKind for Bots {
        fn name(&self) -> &'static str {
            BOT
        }

        fn visible(&self, _: &Core, turn: &Turn<'_>, _: Use) -> anyhow::Result<Vec<Visible>> {
            Ok(self
                .0
                .iter()
                .filter(|(t, _)| *t == turn.thread_id)
                .map(|(_, b)| Visible::new(*b, "Ann"))
                .collect())
        }

        fn section(&self) -> Section {
            Section {
                order: 10,
                heading: "a bot",
                prefix: true,
            }
        }
    }

    const BOT: &str = "test_bot";

    fn turn_of(t: i64) -> Turn<'static> {
        crate::turns::turn_of(t, None)
    }

    fn names(a: &Allowed) -> Option<Vec<&str>> {
        a.0.as_ref().map(|s| s.iter().map(String::as_str).collect())
    }

    fn set_list(core: &Core, kind: &'static str, id: i64, list: &[&str]) {
        let list: Vec<String> = list.iter().map(|s| s.to_string()).collect();
        set(core, ScopeRef::new(kind, id), Some(&list)).unwrap();
    }

    /// No list takes nothing away, an empty one allows nothing, and the lists of the scopes a turn sees meet:
    /// a narrow scope cannot widen what a wide one allows.
    #[test]
    fn the_lists_of_the_scopes_meet() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let t = testutil::conversation(&core);
        core.scopes.register(Arc::new(Bots(vec![(t, 1)]))).unwrap();
        let turn = turn_of(t);
        assert_eq!(allowed(&core, &turn).unwrap(), Allowed(None));
        assert!(allowed(&core, &turn).unwrap().permits("bash"));

        set_list(&core, scopes::ALL, 0, &["bash", "read", "skill"]);
        set_list(&core, scopes::THREAD, t, &["read", "skill", "web_fetch"]);
        set_list(&core, BOT, 1, &["bash", "read", "skill"]);
        assert_eq!(
            names(&allowed(&core, &turn).unwrap()),
            Some(vec!["read", "skill"])
        );
        // Another thread's list does not count.
        set_list(&core, scopes::THREAD, t + 100, &[]);
        assert_eq!(
            names(&allowed(&core, &turn).unwrap()),
            Some(vec!["read", "skill"])
        );

        set_list(&core, BOT, 1, &[]);
        let none = allowed(&core, &turn).unwrap();
        assert_eq!(names(&none), Some(vec![]));
        assert!(!none.permits("read"));

        set(&core, ScopeRef::new(BOT, 1), None).unwrap();
        set(&core, ScopeRef::ALL, None).unwrap();
        let (a, by) = narrowing(&core, &turn).unwrap();
        assert_eq!(names(&a), Some(vec!["read", "skill", "web_fetch"]));
        assert_eq!(
            by,
            [(
                ScopeRef::new(scopes::THREAD, t),
                vec!["read".into(), "skill".into(), "web_fetch".into()]
            )]
        );
    }

    /// A speaker's roles join (any of them allows), and then meet the other lists and the other speakers'; one
    /// role without a list leaves its speaker unlimited by roles (5.4.2).
    #[test]
    fn a_speakers_roles_join_and_the_speakers_meet() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        core.scopes.register(Arc::new(Roles)).unwrap();
        testutil::speakers(&core, &[7, 9]);
        let t = testutil::channel_thread(&core, "1/c1");
        let channel = thread::channel(&core, t).unwrap();
        thread::set_tools(
            &core,
            t,
            Some(&[
                "bash".into(),
                "image_generate".into(),
                "read".into(),
                "web_fetch".into(),
            ]),
        )
        .unwrap();
        let turn = |speakers| Turn {
            speakers,
            ..crate::turns::turn_of(t, channel.as_ref())
        };
        // @everyone-like role 1 without image_generate, role 2 (a moderator) with it.
        set_list(&core, "test_role", 1, &["read", "web_fetch"]);
        set_list(&core, "test_role", 2, &["image_generate", "read"]);
        assert_eq!(
            names(&allowed(&core, &turn(&[7])).unwrap()),
            Some(vec!["image_generate", "read", "web_fetch"])
        );
        // Speaker 9's role 3 has no list: their roles narrow nothing; the thread's list still does.
        assert_eq!(
            names(&allowed(&core, &turn(&[9])).unwrap()),
            Some(vec!["bash", "image_generate", "read", "web_fetch"])
        );
        set_list(&core, "test_role", 3, &["bash"]);
        assert_eq!(
            names(&allowed(&core, &turn(&[9])).unwrap()),
            Some(vec!["bash", "read", "web_fetch"])
        );
        // Two speakers: the one with the fewest tools wins.
        assert_eq!(
            names(&allowed(&core, &turn(&[7, 9])).unwrap()),
            Some(vec!["read", "web_fetch"])
        );
        // A speaker's own list meets the rest.
        set_list(&core, crate::channel::SPEAKER, 7, &["read"]);
        assert_eq!(
            names(&allowed(&core, &turn(&[7, 9])).unwrap()),
            Some(vec!["read"])
        );
        assert_eq!(
            names(&allowed(&core, &turn(&[9])).unwrap()),
            Some(vec!["bash", "read", "web_fetch"])
        );
        // The definitions (no speakers) see neither.
        assert_eq!(
            allowed(&core, &turn(&[])).unwrap(),
            allowed(&core, &crate::turns::turn_of(t, channel.as_ref())).unwrap()
        );
        assert_eq!(
            names(&allowed(&core, &turn(&[])).unwrap()),
            Some(vec!["bash", "image_generate", "read", "web_fetch"])
        );
    }

    /// Changing a list starts a new epoch in the conversations whose definitions see the scope: `all` every one,
    /// a bot's (the host's kind) the bot's, `thread` that one, a speaker's none.
    #[test]
    fn a_change_starts_an_epoch_where_the_definitions_see_it() {
        let (core, _llm, _dir) = testutil::core_only(vec![], 200_000);
        let (a, b) = (testutil::conversation(&core), testutil::conversation(&core));
        let ca = testutil::channel_thread(&core, "1/c1");
        core.scopes
            .register(Arc::new(Bots(vec![(a, 1), (ca, 1), (b, 2)])))
            .unwrap();
        let threads = [a, ca, b];
        let epochs = || threads.map(|t| thread::epoch(&core, t).unwrap());
        let start = epochs();
        let moved = |by: [i64; 3]| {
            let now = epochs();
            (0..3).map(|i| now[i] - start[i]).collect::<Vec<_>>() == by
        };
        set_list(&core, scopes::THREAD, ca, &["read"]);
        assert!(moved([0, 1, 0]));
        set_list(&core, BOT, 1, &["read"]);
        assert!(moved([1, 2, 0]));
        set_list(&core, scopes::ALL, 0, &["read"]);
        assert!(moved([2, 3, 1]));
        // The same list again changes nothing.
        set_list(&core, scopes::ALL, 0, &["read"]);
        assert!(moved([2, 3, 1]));
        set_list(&core, crate::channel::SPEAKER, 7, &[]);
        assert!(moved([2, 3, 1]));
        // A scope of no thread is written all the same.
        set_list(&core, scopes::THREAD, 999, &["read"]);
        assert_eq!(
            get(&core, ScopeRef::new(scopes::THREAD, 999)).unwrap(),
            Some(vec!["read".into()])
        );
    }
}
