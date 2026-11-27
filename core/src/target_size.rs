//! OWNER: StatsNotify. Warns when a Cargo `target` directory of a known repo grows past a limit.
//!
//! Stale build artifacts piled up to 60+ GB once; this makes the next pile-up visible early.
//!
//! Settings (JSON values in `settings`):
//! - `target_size_warn_gb`: number, default 20; 0 turns the check off
//!
//! The walk is a full `du`, so it runs at start (after a short delay) and then every
//! [`CHECK_EVERY`], on a blocking thread. A repo that stays over the limit notifies once: the
//! notification_log row of its dedupe key is kept while it is over and deleted when it drops back.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::i18n::{self, Msg};
use crate::{Core, Notification, NotificationKind, notify};

pub const WARN_KEY: &str = "target_size_warn_gb";
/// Setting holding the targets found over the limit by the last check (what the UI shows as an alert).
const OVER_KEY: &str = "target_size_over";
pub const DEFAULT_WARN_GB: f64 = 20.0;
const CHECK_EVERY: Duration = Duration::from_secs(3 * 3600);
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(120);
const GB: f64 = 1_073_741_824.0;

/// A `target` found over the limit by the last check.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Over {
    pub name: String,
    pub path: String,
    pub gb: f64,
    pub limit_gb: f64,
}

/// Targets over the limit at the last check; empty when none, or when the check is off.
pub fn over(core: &Core) -> anyhow::Result<Vec<Over>> {
    Ok(core.db.setting(OVER_KEY)?.unwrap_or_default())
}

/// A repo whose `target` is watched.
#[derive(Clone, Debug, PartialEq)]
pub struct Watched {
    pub name: String,
    pub target: PathBuf,
}

/// The `target` directory of a Cargo repo at `repo`, when there is one. Projects' worktrees go
/// through here too once they carry their own `target`.
pub fn target_of(repo: &Path) -> Option<PathBuf> {
    let target = repo.join("target");
    (repo.join("Cargo.toml").is_file() && target.is_dir()).then_some(target)
}

/// Every repo whose `target` is known: this app's own checkout (a dev build knows its source
/// path; elsewhere the path does not exist and it is skipped) and the registered projects.
pub fn watched(core: &Core) -> Vec<Watched> {
    let mut repos: Vec<(String, PathBuf)> = Vec::new();
    let own = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    if let Ok(own) = own.canonicalize() {
        repos.push(("my-harness".into(), own));
    }
    match crate::projects::list(core) {
        Ok(ps) => repos.extend(ps.into_iter().map(|p| (p.name, PathBuf::from(p.path)))),
        Err(e) => tracing::warn!("target size: projects: {e:#}"),
    }
    let mut seen = HashSet::new();
    repos
        .into_iter()
        .filter_map(|(name, repo)| {
            let target = target_of(&repo)?.canonicalize().ok()?;
            seen.insert(target.clone())
                .then_some(Watched { name, target })
        })
        .collect()
}

/// Allocated bytes under `dir`, each hard-linked file counted once (incremental artifacts are
/// hard-linked into the build dirs). Unreadable entries are skipped.
pub fn dir_size(dir: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut total = 0;
    let mut inodes = HashSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(md) = entry.path().symlink_metadata() else {
                continue;
            };
            if md.is_dir() {
                stack.push(entry.path());
            } else if md.nlink() <= 1 || inodes.insert((md.dev(), md.ino())) {
                total += md.blocks() * 512;
            }
        }
    }
    total
}

fn dedupe_key(w: &Watched) -> String {
    format!("target_size:{}", w.target.display())
}

/// One pass over every watched target. Returns what was measured (for tests and logs).
pub async fn check(core: &Core) -> anyhow::Result<Vec<(Watched, u64)>> {
    check_targets(core, watched(core)).await
}

async fn check_targets(core: &Core, targets: Vec<Watched>) -> anyhow::Result<Vec<(Watched, u64)>> {
    let limit_gb = core.db.setting::<f64>(WARN_KEY)?.unwrap_or(DEFAULT_WARN_GB);
    if limit_gb <= 0.0 {
        core.db.set_setting(OVER_KEY, &Vec::<Over>::new())?;
        return Ok(Vec::new());
    }
    let limit = (limit_gb * GB) as u64;
    let lang = i18n::lang(core);
    let mut out = Vec::new();
    let mut over = Vec::new();
    for w in targets {
        let dir = w.target.clone();
        let size = tokio::task::spawn_blocking(move || dir_size(&dir)).await?;
        let key = dedupe_key(&w);
        if size > limit {
            over.push(Over {
                name: w.name.clone(),
                path: w.target.display().to_string(),
                gb: size as f64 / GB,
                limit_gb,
            });
            let n = Notification {
                kind: NotificationKind::DiskLow,
                title: Msg::TargetSizeTitle { repo: &w.name }.text(lang),
                body: Msg::TargetSizeBody {
                    path: &w.target.display().to_string(),
                    gb: size as f64 / GB,
                    limit_gb,
                }
                .text(lang),
                link: None,
                bot_id: None,
            };
            notify::send_once(core, n, key).await?;
        } else {
            core.db.with(|c| {
                c.execute("DELETE FROM notification_log WHERE dedupe_key = ?1", [&key])?;
                Ok(())
            })?;
        }
        out.push((w, size));
    }
    core.db.set_setting(OVER_KEY, &over)?;
    Ok(out)
}

pub fn start(core: Arc<Core>) {
    core.clone().spawn(async move {
        tokio::time::sleep(FIRST_CHECK_AFTER).await;
        let mut interval = tokio::time::interval(CHECK_EVERY);
        loop {
            interval.tick().await;
            if let Err(e) = check(&core).await {
                tracing::warn!("target size: {e:#}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CoreEvent;

    #[test]
    fn dir_size_counts_hard_links_once() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a"), vec![1u8; 100_000]).unwrap();
        let one = dir_size(d.path());
        std::fs::hard_link(d.path().join("a"), d.path().join("b")).unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        std::fs::write(d.path().join("sub/c"), vec![1u8; 100_000]).unwrap();
        let two = dir_size(d.path());
        assert!((100_000..200_000).contains(&one), "{one}");
        assert!((200_000..300_000).contains(&two), "{two}");
    }

    #[test]
    fn target_of_needs_cargo_toml_and_target() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(target_of(d.path()), None);
        std::fs::create_dir(d.path().join("target")).unwrap();
        assert_eq!(target_of(d.path()), None);
        std::fs::write(d.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(target_of(d.path()), Some(d.path().join("target")));
    }

    #[tokio::test]
    async fn over_limit_notifies_once_until_it_drops_back() {
        let dir = std::env::temp_dir().join(format!("harness-target-size-{}", std::process::id()));
        let core = Core::open_in_memory(
            dir,
            Arc::new(ioti_router::ScriptedLlm::new([])),
            Arc::new(ioti_router::Catalog::from_models(vec![])),
        )
        .unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(repo.path().join("target")).unwrap();
        std::fs::write(repo.path().join("target/big"), vec![1u8; 300_000]).unwrap();
        let w = Watched {
            name: "demo".into(),
            target: repo.path().join("target"),
        };
        let mut rx = core.events.subscribe();
        let count = |rx: &mut crate::events::Receiver| {
            let mut n = 0;
            while let Ok(e) = rx.try_recv() {
                if matches!(e, CoreEvent::Notification(n) if n.kind == NotificationKind::DiskLow) {
                    n += 1;
                }
            }
            n
        };
        // 100 KB limit, 300 KB used.
        core.db.set_setting(WARN_KEY, &(100_000.0 / GB)).unwrap();
        check_targets(&core, vec![w.clone()]).await.unwrap();
        check_targets(&core, vec![w.clone()]).await.unwrap();
        assert_eq!(count(&mut rx), 1);
        // Back under the limit re-arms; over again notifies again.
        core.db.set_setting(WARN_KEY, &1.0).unwrap();
        check_targets(&core, vec![w.clone()]).await.unwrap();
        core.db.set_setting(WARN_KEY, &(100_000.0 / GB)).unwrap();
        check_targets(&core, vec![w.clone()]).await.unwrap();
        assert_eq!(count(&mut rx), 1);
        assert_eq!(over(&core).unwrap().len(), 1);
        // 0 turns it off.
        core.db.set_setting(WARN_KEY, &0.0).unwrap();
        assert!(check_targets(&core, vec![w]).await.unwrap().is_empty());
        assert!(over(&core).unwrap().is_empty());
    }
}
