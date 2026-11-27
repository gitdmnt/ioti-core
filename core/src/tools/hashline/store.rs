//! Per-thread edit state (omp `pi-edit/src/store.rs`): the file snapshots that back `[path#TAG]`
//! headers, which lines of each snapshot the model was shown, the `CUT`/`PUT` registers, and
//! the repeated no-op guard.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use regex::Regex;

use super::diff;

pub const MAX_PATHS: usize = 256;
pub const MAX_VERSIONS_PER_PATH: usize = 4;
pub const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// Larger files are tagged but not snapshotted (no stale recovery, no seen-lines guard); only
/// their tag and content fingerprint are kept.
pub const MAX_SNAPSHOT_FILE_BYTES: usize = 4 * 1024 * 1024;
/// Larger files get no tag at all (omp `MAX_TAGGED_FILE_BYTES`); `grep` shows them untagged.
pub const MAX_TAGGED_FILE_BYTES: usize = 64 * 1024 * 1024;
pub const NOOP_HARD_LIMIT: u32 = 3;
/// Tags issued per path whose content fingerprint is kept (newest first).
const MAX_ISSUED_PER_PATH: usize = 16;
/// Threads whose stores are kept; the least recently used one goes first.
const MAX_THREADS: usize = 64;

fn round(mut acc: u32, input: u32) -> u32 {
    acc = acc.wrapping_add(input.wrapping_mul(0x85EB_CA77));
    acc.rotate_left(13).wrapping_mul(0x9E37_79B1)
}

/// xxHash32 (seed 0). ponytail: hand-rolled to keep `Cargo.toml` untouched while other tasks
/// edit the workspace; swap for `xxhash-rust` if a second caller appears.
fn xxh32(data: &[u8]) -> u32 {
    const P1: u32 = 0x9E37_79B1;
    const P2: u32 = 0x85EB_CA77;
    const P3: u32 = 0xC2B2_AE3D;
    const P4: u32 = 0x27D4_EB2F;
    const P5: u32 = 0x1656_67B1;
    let word = |chunk: &[u8]| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    let mut rest = data;
    let mut hash = if data.len() >= 16 {
        let mut v = [P1.wrapping_add(P2), P2, 0, 0u32.wrapping_sub(P1)];
        while rest.len() >= 16 {
            for (i, acc) in v.iter_mut().enumerate() {
                *acc = round(*acc, word(&rest[i * 4..]));
            }
            rest = &rest[16..];
        }
        v[0].rotate_left(1)
            .wrapping_add(v[1].rotate_left(7))
            .wrapping_add(v[2].rotate_left(12))
            .wrapping_add(v[3].rotate_left(18))
    } else {
        P5
    };
    hash = hash.wrapping_add(data.len() as u32);
    while rest.len() >= 4 {
        hash = hash
            .wrapping_add(word(rest).wrapping_mul(P3))
            .rotate_left(17)
            .wrapping_mul(P4);
        rest = &rest[4..];
    }
    for &byte in rest {
        hash = hash
            .wrapping_add(u32::from(byte).wrapping_mul(P5))
            .rotate_left(11)
            .wrapping_mul(P1);
    }
    hash ^= hash >> 15;
    hash = hash.wrapping_mul(P2);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(P3);
    hash ^ (hash >> 16)
}

/// The text with trailing spaces, tabs and CRs of every line removed: what a tag covers.
fn normalize_for_tag(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    for segment in text.split_inclusive('\n') {
        let (line, newline) = match segment.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (segment, ""),
        };
        normalized.push_str(line.trim_end_matches([' ', '\t', '\r']));
        normalized.push_str(newline);
    }
    normalized
}

fn tag_of(normalized: &str) -> String {
    #[cfg(test)]
    if let Some(tag) = FORCED_TAG.with(|forced| forced.borrow().clone()) {
        return tag;
    }
    format!("{:04X}", xxh32(normalized.as_bytes()) & 0xffff)
}

/// 64 bits over what the tag covers, kept beside every issued tag: two contents that share
/// the 4 hex digits by chance still differ here. SipHash with fixed keys (`DefaultHasher::new`)
/// is stable within a process, which is all an in-memory store needs.
fn fingerprint_of(normalized: &str) -> u64 {
    use std::hash::{DefaultHasher, Hasher};
    let mut hasher = DefaultHasher::new();
    hasher.write(normalized.as_bytes());
    hasher.finish()
}

/// The 4-hex snapshot tag: xxh32 of the text with trailing spaces, tabs and CRs of every line
/// removed, low 16 bits.
pub fn file_hash(text: &str) -> String {
    tag_of(&normalize_for_tag(text))
}

/// The tag and the 64-bit fingerprint of `text`, from one normalization.
pub fn tag_and_fingerprint(text: &str) -> (String, u64) {
    let normalized = normalize_for_tag(text);
    (tag_of(&normalized), fingerprint_of(&normalized))
}

#[cfg(test)]
thread_local! {
    static FORCED_TAG: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Test hook: every text tags as `tag` on this thread until the guard drops, so any two
/// contents collide on the 4 hex digits.
#[cfg(test)]
pub fn force_tag(tag: &str) -> impl Drop {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FORCED_TAG.with(|forced| forced.borrow_mut().take());
        }
    }
    FORCED_TAG.with(|forced| *forced.borrow_mut() = Some(tag.to_owned()));
    Reset
}

/// Identity of an edit payload for the no-op loop guard.
pub fn payload_hash(text: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Line numbers of the `N:text` / `N-M:text` rows in tool output shown to the model.
pub fn seen_lines_from_body(body: &str) -> Vec<u32> {
    static PREFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[ *]?(\d+)(?:-(\d+))?:").unwrap());
    let mut seen = Vec::new();
    for row in body.split('\n') {
        let Some(c) = PREFIX.captures(row) else {
            continue;
        };
        if let Ok(line) = c[1].parse() {
            seen.push(line);
        }
        if let Some(end) = c.get(2).and_then(|v| v.as_str().parse().ok()) {
            seen.push(end);
        }
    }
    seen
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub text: Arc<str>,
    /// `None` or empty: unrestricted (a `write`, or nothing recorded). Otherwise the 1-based
    /// lines the model was shown in full; `0` marks "restricted, but no line fully shown".
    pub seen_lines: Option<BTreeSet<u32>>,
    /// Whether this is the newest version of its path.
    pub is_head: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Clipboard {
    pub lines: Option<Vec<String>>,
    pub named: Option<HashMap<String, Vec<String>>>,
    pub pending_anon_cuts: Option<Vec<String>>,
}

impl Clipboard {
    /// A call starts with the persisted named registers and an empty anonymous register.
    fn start_batch(source: &Self) -> Self {
        Self {
            named: source.named.clone(),
            ..Self::default()
        }
    }

    fn commit_from(&mut self, fork: &Self) {
        if let Some(named) = &fork.named {
            self.named
                .get_or_insert_default()
                .extend(named.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
    }
}

#[derive(Clone)]
struct Stored {
    text: Arc<str>,
    hash: String,
    seen_lines: Option<BTreeSet<u32>>,
    /// Seen lines inherited from the previous version, held back while this one is unrestricted.
    carried: Vec<u32>,
}

#[derive(Default)]
struct History {
    versions: Vec<Stored>,
    /// `(tag, fingerprint)` of every content a tag was issued for, newest first, including
    /// files too large to snapshot: what a tag meant when the model was given it.
    issued: Vec<(String, u64)>,
    touched: u64,
}

fn note_issued(history: &mut History, tag: &str, fingerprint: u64) {
    history
        .issued
        .retain(|(t, f)| !(t == tag && *f == fingerprint));
    history.issued.insert(0, (tag.to_owned(), fingerprint));
    history.issued.truncate(MAX_ISSUED_PER_PATH);
}

#[derive(Default)]
struct State {
    histories: HashMap<PathBuf, History>,
    clipboard: Clipboard,
    noop: HashMap<PathBuf, (u64, u32)>,
    clock: u64,
}

/// One conversation's edit state. Cheap to clone; clones share the state.
#[derive(Clone, Default)]
pub struct EditStore {
    inner: Arc<Mutex<State>>,
}

fn snapshot(stored: &Stored, index: usize) -> Snapshot {
    Snapshot {
        text: stored.text.clone(),
        seen_lines: stored.seen_lines.clone(),
        is_head: index == 0,
    }
}

impl EditStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record `text` as the current content of `path` and return its tag. `seen_lines` adds to
    /// the lines the model was shown; `None` leaves that set alone.
    pub fn record(&self, path: &Path, text: &str, seen_lines: Option<&[u32]>) -> String {
        self.record_version(path, text, seen_lines, None)
    }

    /// Record the result of an edit of the snapshot `before`: lines the edit did not shift keep
    /// their seen state.
    pub fn record_edit(&self, path: &Path, before: &str, after: &str) -> String {
        self.record_version(path, after, None, Some(before))
    }

    fn record_version(
        &self,
        path: &Path,
        text: &str,
        seen_lines: Option<&[u32]>,
        parent: Option<&str>,
    ) -> String {
        let (hash, fingerprint) = tag_and_fingerprint(text);
        if text.len() > MAX_SNAPSHOT_FILE_BYTES {
            // No snapshot, but the fingerprint, so a chance tag match is still caught.
            let mut state = self.lock();
            state.clock += 1;
            let touched = state.clock;
            let history = state.histories.entry(path.to_owned()).or_default();
            history.touched = touched;
            note_issued(history, &hash, fingerprint);
            evict(&mut state);
            return hash;
        }
        let mut state = self.lock();
        let carried = carried_from_parent(&state, path, text, parent);
        state.clock += 1;
        let touched = state.clock;
        let history = state.histories.entry(path.to_owned()).or_default();
        history.touched = touched;
        note_issued(history, &hash, fingerprint);
        if let Some(index) = history
            .versions
            .iter()
            .position(|v| v.hash == hash && &*v.text == text)
        {
            let version = history.versions.remove(index);
            history.versions.insert(0, version);
        } else {
            history.versions.insert(
                0,
                Stored {
                    text: Arc::from(text),
                    hash: hash.clone(),
                    seen_lines: None,
                    carried: Vec::new(),
                },
            );
            history.versions.truncate(MAX_VERSIONS_PER_PATH);
        }
        let stored = &mut history.versions[0];
        merge_seen(stored, seen_lines);
        if parent.is_some() && !carried.is_empty() {
            merge_seen(stored, Some(&carried));
        } else {
            carry_into(stored, carried);
        }
        evict(&mut state);
        hash
    }

    pub fn record_seen_lines(&self, path: &Path, hash: &str, lines: &[u32]) {
        let mut state = self.lock();
        touch(&mut state, path);
        if let Some(version) = state
            .histories
            .get_mut(path)
            .and_then(|h| h.versions.iter_mut().find(|v| v.hash == hash))
        {
            merge_seen(version, Some(lines));
        }
    }

    fn find(&self, path: &Path, pred: impl Fn(&Stored) -> bool) -> Option<Snapshot> {
        let mut state = self.lock();
        touch(&mut state, path);
        let versions = &state.histories.get(path)?.versions;
        let index = versions.iter().position(pred)?;
        Some(snapshot(&versions[index], index))
    }

    #[cfg(test)]
    pub fn head(&self, path: &Path) -> Option<Snapshot> {
        self.find(path, |_| true)
    }

    pub fn by_hash(&self, path: &Path, hash: &str) -> Option<Snapshot> {
        self.find(path, |v| v.hash == hash)
    }

    pub fn by_content(&self, path: &Path, text: &str) -> Option<Snapshot> {
        self.find(path, |v| &*v.text == text)
    }

    pub fn has_hash(&self, path: &Path, hash: &str) -> bool {
        self.by_hash(path, hash).is_some()
            || self
                .lock()
                .histories
                .get(path)
                .is_some_and(|h| h.issued.iter().any(|(t, _)| t == hash))
    }

    /// Whether `text` is the content the newest issue of `tag` for `path` was made for.
    /// `None` when this store never issued `tag` for `path` (a tag from before a restart, or
    /// from another conversation): only the 4 hex digits can be compared then.
    pub fn tag_names_content(&self, path: &Path, tag: &str, text: &str) -> Option<bool> {
        let (_, fingerprint) = tag_and_fingerprint(text);
        let state = self.lock();
        let (_, issued) = state
            .histories
            .get(path)?
            .issued
            .iter()
            .find(|(t, _)| t.eq_ignore_ascii_case(tag))?;
        Some(*issued == fingerprint)
    }

    /// Newest first.
    pub fn versions(&self, path: &Path) -> Vec<Snapshot> {
        let mut state = self.lock();
        touch(&mut state, path);
        state.histories.get(path).map_or_else(Vec::new, |h| {
            h.versions
                .iter()
                .enumerate()
                .map(|(i, v)| snapshot(v, i))
                .collect()
        })
    }

    pub fn paths_with_hash(&self, hash: &str) -> Vec<PathBuf> {
        let state = self.lock();
        let mut paths: Vec<PathBuf> = state
            .histories
            .iter()
            .filter(|(_, h)| {
                h.versions.iter().any(|v| v.hash == hash) || h.issued.iter().any(|(t, _)| t == hash)
            })
            .map(|(path, _)| path.clone())
            .collect();
        paths.sort();
        paths
    }

    pub fn invalidate(&self, path: &Path) {
        self.lock().histories.remove(path);
    }

    /// Move the history of `from` to `to` (a rename), merging with what `to` already had.
    pub fn relocate(&self, from: &Path, to: &Path) {
        let mut state = self.lock();
        state.clock += 1;
        let touched = state.clock;
        let Some(source) = state.histories.remove(from) else {
            return;
        };
        let mut merged = source.versions;
        let mut issued = source.issued;
        if let Some(destination) = state.histories.remove(to) {
            merged.extend(destination.versions);
            issued.extend(destination.issued);
        }
        let mut hashes = BTreeSet::new();
        merged.retain(|v| hashes.insert(v.hash.clone()));
        merged.truncate(MAX_VERSIONS_PER_PATH);
        let mut seen = BTreeSet::new();
        issued.retain(|entry| seen.insert(entry.clone()));
        issued.truncate(MAX_ISSUED_PER_PATH);
        state.histories.insert(
            to.to_owned(),
            History {
                versions: merged,
                issued,
                touched,
            },
        );
    }

    pub fn start_clipboard_batch(&self) -> Clipboard {
        Clipboard::start_batch(&self.lock().clipboard)
    }

    pub fn commit_clipboard(&self, fork: &Clipboard) {
        self.lock().clipboard.commit_from(fork);
    }

    /// Count consecutive identical no-op payloads for `path`: `(count, escalate)`.
    pub fn record_noop(&self, path: &Path, payload: u64) -> (u32, bool) {
        let mut state = self.lock();
        let count = state
            .noop
            .get(path)
            .filter(|(hash, _)| *hash == payload)
            .map_or(1, |(_, count)| count + 1);
        state.noop.insert(path.to_owned(), (payload, count));
        (count, count >= NOOP_HARD_LIMIT)
    }

    pub fn reset_noop(&self, path: &Path) {
        self.lock().noop.remove(path);
    }
}

fn merge_seen(stored: &mut Stored, lines: Option<&[u32]>) {
    let Some(lines) = lines else { return };
    let seen = stored.seen_lines.get_or_insert_default();
    seen.extend(lines.iter().copied());
    if !seen.is_empty() {
        seen.extend(std::mem::take(&mut stored.carried));
    }
}

fn carry_into(stored: &mut Stored, carried: Vec<u32>) {
    if carried.is_empty() {
        return;
    }
    match stored.seen_lines.as_mut() {
        Some(seen) if !seen.is_empty() => seen.extend(carried),
        _ => {
            stored.carried.extend(carried);
            stored.carried.sort_unstable();
            stored.carried.dedup();
        }
    }
}

fn carried_from_parent(state: &State, path: &Path, text: &str, parent: Option<&str>) -> Vec<u32> {
    let versions = state
        .histories
        .get(path)
        .map_or(&[][..], |h| h.versions.as_slice());
    let (parent_text, parent_seen): (&str, Option<&BTreeSet<u32>>) = match parent {
        Some(before) => (
            before,
            versions
                .iter()
                .find(|v| &*v.text == before)
                .and_then(|v| v.seen_lines.as_ref()),
        ),
        None => match versions.first() {
            Some(v) => (&*v.text, v.seen_lines.as_ref()),
            None => return Vec::new(),
        },
    };
    if parent_text == text {
        return Vec::new();
    }
    carried_seen_lines(parent_text, text, parent_seen)
}

/// Seen lines of `parent` that sit unchanged at the same line number in `child`.
fn carried_seen_lines(parent: &str, child: &str, seen: Option<&BTreeSet<u32>>) -> Vec<u32> {
    let seen = seen.filter(|s| !s.is_empty());
    let old: Vec<&str> = parent.split('\n').collect();
    let new: Vec<&str> = child.split('\n').collect();
    let mut unshifted = Vec::new();
    if let Some(runs) = diff::line_runs_within(&old, &new) {
        let (mut old_line, mut new_line) = (1u32, 1u32);
        for run in runs {
            if run.added {
                new_line += run.count;
            } else if run.removed {
                old_line += run.count;
            } else {
                if old_line == new_line {
                    unshifted.push(old_line..old_line + run.count);
                }
                old_line += run.count;
                new_line += run.count;
            }
        }
    } else {
        let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count() as u32;
        unshifted.push(1..prefix + 1);
        if old.len() == new.len() {
            let len = old.len() as u32;
            let suffix = old
                .iter()
                .rev()
                .zip(new.iter().rev())
                .take_while(|(a, b)| a == b)
                .count() as u32;
            unshifted.push(len - suffix + 1..len + 1);
        }
    }
    let mut carried = Vec::new();
    for range in unshifted {
        match seen {
            Some(seen) => carried.extend(seen.range(range)),
            None => carried.extend(range),
        }
    }
    carried
}

fn touch(state: &mut State, path: &Path) {
    state.clock += 1;
    let clock = state.clock;
    if let Some(history) = state.histories.get_mut(path) {
        history.touched = clock;
    }
}

fn evict(state: &mut State) {
    let bytes = |state: &State| -> usize {
        state
            .histories
            .values()
            .flat_map(|h| &h.versions)
            .map(|v| v.text.len())
            .sum()
    };
    while state.histories.len() > MAX_PATHS || bytes(state) > MAX_TOTAL_BYTES {
        let Some(oldest) = state
            .histories
            .iter()
            .min_by_key(|(_, h)| h.touched)
            .map(|(path, _)| path.clone())
        else {
            break;
        };
        state.histories.remove(&oldest);
    }
}

/// The edit state of a conversation thread. The main thread of a bot and every task run in
/// their own thread ids, so their tags, seen lines and registers never mix. In memory only:
/// after a restart a tag is unknown and the edit reply tells the model the current one.
pub fn for_thread(thread_id: i64) -> EditStore {
    #[derive(Default)]
    struct Registry {
        clock: u64,
        /// Thread id to last use and store.
        stores: HashMap<i64, (u64, EditStore)>,
    }
    static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);
    let mut guard = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    guard.clock += 1;
    let clock = guard.clock;
    let stores = &mut guard.stores;
    if !stores.contains_key(&thread_id) && stores.len() >= MAX_THREADS {
        let oldest = stores
            .iter()
            .min_by_key(|(_, (t, _))| *t)
            .map(|(id, _)| *id);
        if let Some(oldest) = oldest {
            stores.remove(&oldest);
        }
    }
    let entry = stores
        .entry(thread_id)
        .or_insert_with(|| (clock, EditStore::new()));
    entry.0 = clock;
    entry.1.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_hash_matches_omp() {
        assert_eq!(file_hash("a \n b\t\r\nc"), "80BA");
        assert_eq!(file_hash("hello\n"), "5BF9");
        assert_eq!(file_hash(""), "5D05");
        // Trailing whitespace does not change the tag; a 16+ byte input takes the striped path.
        assert_eq!(
            file_hash("fn main() {}  \nlet x = 1;\t\n"),
            file_hash("fn main() {}\nlet x = 1;\n")
        );
    }

    #[test]
    fn xxh32_reference_vectors() {
        assert_eq!(xxh32(b""), 0x02CC_5D05);
        assert_eq!(xxh32(b"a"), 0x550D_7456);
        assert_eq!(xxh32(b"abc"), 0x32D1_53FF);
        assert_eq!(
            xxh32(b"Nobody inspects the spammish repetition"),
            0xE229_3B2F
        );
    }

    #[test]
    fn snapshots_deduplicate_promote_and_union_seen_lines() {
        let store = EditStore::new();
        let path = Path::new("a.ts");
        let first = store.record(path, "one", Some(&[1]));
        store.record(path, "two", Some(&[2]));
        assert_eq!(&*store.head(path).unwrap().text, "two");
        assert_eq!(store.record(path, "one", Some(&[3])), first);
        let head = store.head(path).unwrap();
        assert_eq!(&*head.text, "one");
        assert_eq!(head.seen_lines.unwrap(), BTreeSet::from([1, 3]));
        assert_eq!(store.versions(path).len(), 2);
    }

    fn lines(count: u32, edit: impl Fn(u32) -> Option<String>) -> String {
        (1..=count)
            .map(|n| edit(n).unwrap_or_else(|| format!("line {n}")))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn outside_change_carries_only_unshifted_unchanged_seen_lines() {
        let path = Path::new("f.txt");
        let partial: Vec<u32> = (47..=55).collect();
        let read_after = |changed: String| {
            let store = EditStore::new();
            store.record(
                path,
                &lines(60, |_| None),
                Some(&(1..=60).collect::<Vec<_>>()),
            );
            store.record(path, &changed, Some(&partial));
            store.head(path).unwrap().seen_lines.unwrap()
        };
        let line_50 = read_after(lines(60, |n| (n == 50).then(|| "line FIFTY".into())));
        assert!(line_50.contains(&5) && line_50.contains(&60));
        let shifted = read_after(format!("new top\n{}", lines(60, |_| None)));
        assert!(!shifted.contains(&5), "an insertion above shifts line 5");
        assert!(
            shifted.contains(&50),
            "the partial read itself still counts"
        );
        let rewritten = read_after(lines(60, |n| (n == 5).then(|| "line FIVE".into())));
        assert!(!rewritten.contains(&5), "a changed line carries nothing");
    }

    #[test]
    fn unrestricted_version_holds_carried_lines_until_it_is_restricted() {
        let store = EditStore::new();
        let path = Path::new("f.txt");
        store.record(path, &lines(10, |_| None), Some(&[5]));
        let changed = lines(10, |n| (n == 9).then(|| "line NINE".into()));
        let tag = store.record(path, &changed, Some(&[]));
        assert!(store.head(path).unwrap().seen_lines.unwrap().is_empty());
        store.record_seen_lines(path, &tag, &[9]);
        assert_eq!(
            store.head(path).unwrap().seen_lines.unwrap(),
            BTreeSet::from([5, 9])
        );
    }

    #[test]
    fn version_and_path_limits_are_enforced() {
        let store = EditStore::new();
        for i in 0..=MAX_VERSIONS_PER_PATH {
            store.record(Path::new("a"), &format!("v{i}"), None);
        }
        assert!(store.by_content(Path::new("a"), "v0").is_none());
        assert!(store.by_content(Path::new("a"), "v1").is_some());
        for i in 0..MAX_PATHS {
            store.record(Path::new(&format!("p{i}")), "x", None);
        }
        assert!(
            store.head(Path::new("a")).is_none(),
            "least recently used path goes"
        );
    }

    #[test]
    fn relocation_merges_and_rewrites_paths() {
        let store = EditStore::new();
        let shared = store.record(Path::new("from"), "same", Some(&[1]));
        store.record(Path::new("to"), "older", None);
        store.relocate(Path::new("from"), Path::new("to"));
        assert!(store.head(Path::new("from")).is_none());
        assert!(store.by_hash(Path::new("to"), &shared).is_some());
        assert_eq!(store.paths_with_hash(&shared), [PathBuf::from("to")]);
    }

    #[test]
    fn an_issued_tag_remembers_the_content_it_named() {
        let store = EditStore::new();
        let path = Path::new("a.rs");
        let tag = store.record(path, "one  \ntwo\n", None);
        assert_eq!(
            store.tag_names_content(path, &tag, "one\ntwo\n"),
            Some(true)
        );
        assert_eq!(store.tag_names_content(Path::new("b.rs"), &tag, "x"), None);
        assert_eq!(store.tag_names_content(path, "0000", "x"), None);
        let _collide = force_tag(&tag);
        assert_eq!(store.tag_names_content(path, &tag, "three\n"), Some(false));
        // The newest content issued under the tag is what it names.
        store.record(path, "three\n", None);
        assert_eq!(store.tag_names_content(path, &tag, "three\n"), Some(true));
        assert_eq!(
            store.tag_names_content(path, &tag, "one\ntwo\n"),
            Some(false)
        );
        store.relocate(path, Path::new("b.rs"));
        assert_eq!(
            store.tag_names_content(Path::new("b.rs"), &tag, "three\n"),
            Some(true)
        );
    }

    #[test]
    fn files_too_large_to_snapshot_keep_only_their_tag_and_fingerprint() {
        let store = EditStore::new();
        let path = Path::new("big");
        let text = "x".repeat(MAX_SNAPSHOT_FILE_BYTES + 1);
        let tag = store.record(path, &text, None);
        assert!(store.head(path).is_none());
        assert!(store.has_hash(path, &tag));
        assert_eq!(store.paths_with_hash(&tag), [PathBuf::from("big")]);
        assert_eq!(store.tag_names_content(path, &tag, &text), Some(true));
        let _collide = force_tag(&tag);
        let other = "y".repeat(MAX_SNAPSHOT_FILE_BYTES + 1);
        assert_eq!(store.tag_names_content(path, &tag, &other), Some(false));
    }

    #[test]
    fn noop_counter_escalates_on_the_same_payload_only() {
        let store = EditStore::new();
        let path = Path::new("a");
        assert_eq!(store.record_noop(path, 1), (1, false));
        assert_eq!(store.record_noop(path, 1), (2, false));
        assert_eq!(store.record_noop(path, 1), (3, true));
        assert_eq!(store.record_noop(path, 2), (1, false));
        store.reset_noop(path);
        assert_eq!(store.record_noop(path, 2), (1, false));
    }

    #[test]
    fn named_registers_persist_across_batches_but_the_anonymous_one_does_not() {
        let store = EditStore::new();
        let mut batch = store.start_clipboard_batch();
        batch.lines = Some(vec!["anon".into()]);
        batch
            .named
            .get_or_insert_default()
            .insert("keep".into(), vec!["named".into()]);
        store.commit_clipboard(&batch);
        let next = store.start_clipboard_batch();
        assert!(next.lines.is_none());
        assert_eq!(next.named.unwrap()["keep"], ["named"]);
    }

    #[test]
    fn threads_have_separate_stores() {
        let (a, b) = (for_thread(-101), for_thread(-102));
        a.record(Path::new("f"), "text", None);
        assert!(for_thread(-101).head(Path::new("f")).is_some());
        assert!(b.head(Path::new("f")).is_none());
    }
}
