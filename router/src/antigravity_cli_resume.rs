//! Where each conversation's agy session outlives its process: a `--gemini-dir` per conversation under
//! `Sessions::root`, and beside it `<name>.json` (`Saved`), what that session has seen. A new process opens it
//! again with `session/resume` and gets only the messages after it; anything else starts the directory over.

use std::collections::HashSet;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::*;

/// The live agy of each conversation (by `StreamOptions::session_id`) and the directory of their sessions.
pub(crate) struct Sessions {
    live: Mutex<HashMap<String, Slot>>,
    /// `None`: a private temporary directory, made on first use (`AuthStore::in_memory`).
    root: Option<PathBuf>,
    temp: OnceLock<Option<tempfile::TempDir>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Sessions {
    pub(crate) fn new(root: Option<PathBuf>) -> Self {
        Self {
            live: Mutex::default(),
            root,
            temp: OnceLock::new(),
        }
    }

    /// The slot of `key`, after dropping the slots nobody uses that hold no process.
    pub(super) fn slot(&self, key: &str) -> Slot {
        let mut map = self.live.lock().unwrap();
        map.retain(|_, slot| {
            Arc::strong_count(slot) > 1 || slot.try_lock().map_or(true, |guard| guard.is_some())
        });
        map.entry(key.to_owned()).or_default().clone()
    }

    /// The `--gemini-dir` of `key`'s session; its `Saved` is the same path with `.json`.
    pub(super) fn dir(&self, key: &str) -> Result<PathBuf> {
        let root = match &self.root {
            Some(root) => root.clone(),
            None => self
                .temp
                .get_or_init(|| {
                    tempfile::Builder::new()
                        .prefix("ioti-agy-sessions-")
                        .tempdir()
                        .ok()
                })
                .as_ref()
                .ok_or_else(|| anyhow!("Cannot create the Antigravity CLI session directory"))?
                .path()
                .to_owned(),
        };
        std::fs::create_dir_all(&root)?;
        Ok(root.join(name(key)))
    }

    /// Signing out: stops the processes nobody uses and deletes every session they leave.
    pub(crate) fn clear(&self) {
        self.live.lock().unwrap().clear();
        self.prune(|_| false);
    }

    /// Deletes the sessions of every key but `keys` (the conversations that still exist).
    pub(crate) fn retain(&self, keys: impl IntoIterator<Item = String>) {
        let keep: HashSet<String> = keys.into_iter().map(|k| name(&k)).collect();
        self.prune(|n| keep.contains(n));
    }

    /// Deletes the directories and `Saved` files under the root whose name `keep` refuses, except those of the
    /// keys a stream holds or a process runs in.
    fn prune(&self, keep: impl Fn(&str) -> bool) {
        let root = match &self.root {
            Some(root) => root.clone(),
            None => match self.temp.get().and_then(Option::as_ref) {
                Some(temp) => temp.path().to_owned(),
                None => return,
            },
        };
        let map = self.live.lock().unwrap();
        let busy: HashSet<String> = map
            .iter()
            .filter(|(_, slot)| {
                Arc::strong_count(slot) > 1 || slot.try_lock().map_or(true, |guard| guard.is_some())
            })
            .map(|(key, _)| name(key))
            .collect();
        let Ok(entries) = std::fs::read_dir(&root) else {
            return;
        };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            let stem = file.strip_suffix(".json").unwrap_or(&file);
            if !keep(stem) && !busy.contains(stem) {
                remove(&entry.path());
            }
        }
    }
}

/// A file or directory name for `key`: itself when it is short and plain, else a hash of it.
fn name(key: &str) -> String {
    if !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        key.to_owned()
    } else {
        format!("h{}", &oauth::hex(&Sha256::digest(key.as_bytes()))[..32])
    }
}

fn remove(path: &Path) {
    let result = if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    if let Err(e) = result
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("could not delete {}: {e}", path.display());
    }
}

/// A session's directory and `Saved` go: it will not be resumed.
pub(super) fn forget(dir: &Path) {
    remove(&saved_path(dir));
    remove(dir);
}

fn saved_path(dir: &Path) -> PathBuf {
    dir.with_extension("json")
}

/// What the agy session in a directory has seen, written when a turn ends with nothing pending in it and deleted
/// before anything more is sent: while it exists the session holds exactly `count` messages.
#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub(super) struct Saved {
    pub session: String,
    /// `digest_text` of the system prompt the session was made with.
    pub system: String,
    pub count: usize,
    /// `digest` of those messages.
    pub digest: String,
    /// The `configOptions` of `session/new`, for when `session/resume` does not repeat them.
    pub config: Value,
}

impl Saved {
    pub fn load(dir: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(saved_path(dir)).ok()?).ok()
    }

    pub fn store(&self, dir: &Path) {
        if let Err(e) = serde_json::to_vec(self)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| rewrite_private(&saved_path(dir), &bytes))
        {
            tracing::warn!("could not save the Antigravity CLI session: {e:#}");
        }
    }

    pub fn discard(dir: &Path) {
        remove(&saved_path(dir));
    }

    /// How many of `messages` the session already has, when it can go on with the rest: the same system
    /// prompt, those messages unchanged, and only user input after them. A changed system prompt starts over,
    /// as agy's handling of a different one on `session/resume` is unknown.
    pub fn resumes(&self, system: &str, messages: &[Message]) -> Option<usize> {
        (self.system == digest_text(system)
            && self.count > 0
            && self.count < messages.len()
            && messages[self.count..]
                .iter()
                .all(|m| matches!(m, Message::User { .. }))
            && digest(&messages[..self.count]) == self.digest)
            .then_some(self.count)
    }
}

pub(super) fn digest(messages: &[Message]) -> String {
    let mut hash = Sha256::new();
    for message in messages {
        let bytes = serde_json::to_vec(message).unwrap_or_default();
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(&bytes);
    }
    oauth::hex(&hash.finalize())
}

pub(super) fn digest_text(text: &str) -> String {
    oauth::hex(&Sha256::digest(text.as_bytes()))
}

/// Deletes what agy keeps of every conversation in `dir` but `session` (summaries made for a replay, sessions
/// before a resume). Run while no process uses `dir`.
pub(super) fn keep_only(dir: &Path, session: &str) {
    for part in ["conversations", "brain", "annotations"] {
        let Ok(entries) = std::fs::read_dir(dir.join("antigravity-cli").join(part)) else {
            continue;
        };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if file.split('.').next() != Some(session) {
                remove(&entry.path());
            }
        }
    }
}
