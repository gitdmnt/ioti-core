//! Writing a validated patch. Within the process, every file the call touches is locked; each
//! file is checked once more against the bytes that were validated; then the files are
//! written, and when one fails the files already written are put back.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex};

use super::apply::mismatch;
use super::store::EditStore;
use super::{FileText, Op, Staged, messages};

static LOCKED: LazyLock<(Mutex<HashSet<PathBuf>>, Condvar)> = LazyLock::new(Default::default);

/// Paths held by one `edit` or `write` call; other calls in this process that touch any of
/// them wait until it drops. The main thread of a bot and its tasks share the process, so two
/// of them writing one file take turns instead of interleaving check and write.
pub struct FileLock {
    paths: Vec<PathBuf>,
}

/// Take every path at once (no partial holds, so no lock-order deadlock).
pub fn lock_files(paths: impl IntoIterator<Item = PathBuf>) -> FileLock {
    let mut paths: Vec<PathBuf> = paths.into_iter().collect();
    paths.sort();
    paths.dedup();
    let (held, released) = &*LOCKED;
    let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
    while paths.iter().any(|path| held.contains(path)) {
        held = released.wait(held).unwrap_or_else(|e| e.into_inner());
    }
    held.extend(paths.iter().cloned());
    FileLock { paths }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let (held, released) = &*LOCKED;
        let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
        for path in &self.paths {
            held.remove(path);
        }
        released.notify_all();
    }
}

/// Test hooks: a callback between validation and the final check, and injected I/O failures.
#[cfg(test)]
pub mod faults {
    use std::cell::RefCell;
    use std::io;
    use std::path::{Path, PathBuf};

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        Write,
        Remove,
    }

    struct Fault {
        kind: Kind,
        path: PathBuf,
        /// Matching calls that still succeed before the one that fails.
        after: usize,
    }

    thread_local! {
        static FAULTS: RefCell<Vec<Fault>> = const { RefCell::new(Vec::new()) };
        static BEFORE_COMMIT: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// On this thread, the `after + 1`-th call of `kind` on `path` fails, once. Faults on one
    /// path are used up in the order they were added.
    pub fn fail(kind: Kind, path: &Path, after: usize) {
        FAULTS.with(|faults| {
            faults.borrow_mut().push(Fault {
                kind,
                path: path.to_owned(),
                after,
            });
        });
    }

    /// Run `hook` once, after the next `edit` on this thread has validated its patch and
    /// before it takes the locks and checks the files again.
    pub fn before_commit(hook: impl FnOnce() + 'static) {
        BEFORE_COMMIT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn run_before_commit() {
        if let Some(hook) = BEFORE_COMMIT.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }

    pub(super) fn check(kind: Kind, path: &Path) -> io::Result<()> {
        FAULTS.with(|faults| {
            let mut faults = faults.borrow_mut();
            let Some(index) = faults
                .iter()
                .position(|fault| fault.kind == kind && fault.path == path)
            else {
                return Ok(());
            };
            if faults[index].after > 0 {
                faults[index].after -= 1;
                return Ok(());
            }
            faults.remove(index);
            Err(io::Error::other("injected failure"))
        })
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    faults::check(faults::Kind::Write, path)?;
    std::fs::write(path, bytes)
}

fn remove_file(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    faults::check(faults::Kind::Remove, path)?;
    std::fs::remove_file(path)
}

/// The file must still be what was validated: otherwise the edit was computed against content
/// that is gone, and it is refused the way a stale tag is.
fn recheck(file: &Staged, store: &EditStore) -> Result<(), String> {
    if file.op == Op::Noop {
        return Ok(());
    }
    let bytes = match std::fs::read(&file.absolute) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Err(messages::file_not_found(&file.display));
        }
        Err(e) => return Err(format!("Cannot read `{}`: {e}.", file.display)),
    };
    if bytes != file.original {
        return Err(match FileText::decode(&bytes) {
            Ok(read) => mismatch(
                &file.display,
                &file.anchor_lines,
                &file.absolute,
                &read.text,
                &file.tag,
                store,
            )
            .message()
            .to_owned(),
            Err(valid_up_to) => format!(
                "{} is not valid UTF-8 at byte {valid_up_to}; refusing to edit",
                file.display
            ),
        });
    }
    if let Some((dest, path)) = &file.move_to
        && path.exists()
    {
        return Err(format!(
            "MV destination {dest} already exists. Pick another path, or delete it first with \
             `REM` under its own header."
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Change {
    Rewrote,
    Deleted,
    /// The source of an `MV`, removed after its content went to the destination.
    MovedAway,
    /// The destination of an `MV`.
    Created,
}

impl Change {
    fn undone(self) -> &'static str {
        match self {
            Change::Rewrote => "restored to its content before this call",
            Change::Deleted => "restored (this call had deleted it)",
            Change::MovedAway => "restored (this call had moved it away)",
            Change::Created => "removed again (it was the MV destination)",
        }
    }

    /// The state left when undoing failed; `done`: the change itself had succeeded.
    fn left(self, done: bool) -> &'static str {
        match (self, done) {
            (Change::Rewrote, true) => "keeps the new content written by this call",
            (Change::Deleted, true) => "stays deleted",
            (Change::MovedAway, true) => {
                "stays deleted; its edited content is at the MV destination"
            }
            (Change::Created, true) => "remains as the MV destination with the edited content",
            (Change::Rewrote | Change::Created, false) => {
                "its write failed and so did restoring it; its content may be incomplete, check it"
            }
            (Change::Deleted | Change::MovedAway, false) => {
                "its removal failed and so did restoring it; check whether it exists and is intact"
            }
        }
    }
}

/// One change of the call, logged before it is attempted, so a write that fails partway is
/// undone too.
struct Step<'a> {
    path: &'a Path,
    shown: &'a str,
    change: Change,
    original: &'a [u8],
    done: bool,
}

fn step<'a>(
    log: &mut Vec<Step<'a>>,
    path: &'a Path,
    shown: &'a str,
    change: Change,
    original: &'a [u8],
    run: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    log.push(Step {
        path,
        shown,
        change,
        original,
        done: false,
    });
    run()?;
    if let Some(last) = log.last_mut() {
        last.done = true;
    }
    Ok(())
}

fn write_staged<'a>(file: &'a Staged, log: &mut Vec<Step<'a>>) -> io::Result<()> {
    let original = file.original.as_slice();
    let source = (file.absolute.as_path(), file.display.as_str());
    match file.op {
        Op::Noop => Ok(()),
        Op::Delete => step(log, source.0, source.1, Change::Deleted, original, || {
            remove_file(source.0)
        }),
        Op::Update => {
            let persisted = file.persisted.as_deref().unwrap_or_default().as_bytes();
            let Some((dest_shown, dest)) = &file.move_to else {
                return step(log, source.0, source.1, Change::Rewrote, original, || {
                    write_file(source.0, persisted)
                });
            };
            // ponytail: directories created for an MV destination stay after a rollback.
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            step(log, dest, dest_shown, Change::Created, &[], || {
                write_file(dest, persisted)
            })?;
            step(log, source.0, source.1, Change::MovedAway, original, || {
                remove_file(source.0)
            })
        }
    }
}

fn undo(step: &Step<'_>) -> io::Result<()> {
    match step.change {
        Change::Created => match remove_file(step.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        },
        Change::Rewrote | Change::Deleted | Change::MovedAway => {
            write_file(step.path, step.original)
        }
    }
}

/// Put back every logged change, newest first, and say what state the files are in.
fn rollback(failed: &str, error: &io::Error, log: &[Step<'_>]) -> String {
    let mut restored = Vec::new();
    let mut states = Vec::new();
    let mut complete = true;
    // An MV source that could not be restored keeps its destination: the only copy left.
    let mut unrestored_source: Option<&str> = None;
    for step in log.iter().rev() {
        if let (Change::Created, Some(source)) = (step.change, unrestored_source.take()) {
            states.push(format!(
                "- `{}`: kept with the edited content, because `{source}` could not be restored",
                step.shown
            ));
            continue;
        }
        match undo(step) {
            Ok(()) => {
                if step.done {
                    restored.push(format!("- `{}`: {}", step.shown, step.change.undone()));
                }
                states.push(format!("- `{}`: {}", step.shown, step.change.undone()));
            }
            Err(e) => {
                complete = false;
                if let Change::MovedAway = step.change {
                    unrestored_source = Some(step.shown);
                }
                states.push(format!(
                    "- `{}`: {} (undoing failed: {e})",
                    step.shown,
                    step.change.left(step.done)
                ));
            }
        }
    }
    let head = format!("Cannot write `{failed}`: {error}.");
    if !complete {
        states.reverse();
        return format!(
            "{head} Putting this call's changes back failed too, so the files are left in this \
             state; files of later sections were not touched:\n{}",
            states.join("\n")
        );
    }
    if restored.is_empty() {
        return format!("{head} No file was changed.");
    }
    restored.reverse();
    format!(
        "{head} The files this call had already changed were put back, so no file was \
         changed:\n{}",
        restored.join("\n")
    )
}

/// Write the staged files. Nothing is written when any file changed since it was validated;
/// a failed write undoes the writes before it.
pub(super) fn commit(staged: &[Staged], store: &EditStore) -> Result<(), String> {
    #[cfg(test)]
    faults::run_before_commit();
    let _lock = lock_files(staged.iter().flat_map(|file| {
        std::iter::once(file.absolute.clone())
            .chain(file.move_to.as_ref().map(|(_, path)| path.clone()))
    }));
    for file in staged {
        recheck(file, store)?;
    }
    let mut log = Vec::new();
    for file in staged {
        if let Err(error) = write_staged(file, &mut log) {
            return Err(rollback(&file.display, &error, &log));
        }
    }
    Ok(())
}
