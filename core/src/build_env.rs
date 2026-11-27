//! OWNER: CoreProjects. The environment every `bash` command gets so that the builds of all tasks share the
//! machine instead of each taking all of it.
//!
//! - One jobserver for every build. cargo starts one rustc per core, so three tasks building at once ran 30
//!   on 10 cores. `CARGO_MAKEFLAGS` names a fifo of [`JOBS_KEY`] tokens (the GNU make protocol); cargo, rustc
//!   (codegen threads, the link runs inside a token) and sccache take them from there, so the count holds for
//!   all tasks together. Each cargo also owns one token of its own, so n builds run up to `tokens + n`.
//!   `MAKEFLAGS` is left alone: the make of macOS (3.81) does not know `fifo:`.
//! - sccache as `RUSTC_WRAPPER`, when it is installed, with its cache and server under the app's cache
//!   directory. A task's worktree builds check and test artifacts the main checkout never made; the
//!   dependencies among them come from the cache after the first task. Workspace crates stay incremental and
//!   uncached (`SCCACHE_ALLOW_INCREMENTAL=1`). No `SCCACHE_BASEDIRS`: dependencies hit without it (their
//!   paths are in `~/.cargo`), and it is fixed when the server starts while worktrees come and go.
//!   No `SCCACHE_CLIENT_SIDE` either: a full clippy of a fresh worktree took 3 times the CPU with it.
//!   The server compiles with a pool of its own, but each of its clients waits holding a cargo token, so
//!   the count above holds but for the server's short dep-info runs (15 rustc seen with 8 tokens, 3 builds).
//!
//! A command killed on timeout or cancel loses the tokens its processes held. No command running means no
//! token is in use, so the pool is filled again each time the last one ends.
//!
//! Settings: `build_jobs`, number of tokens; unset = cores - 2. Read at start and when saved ([`apply`]).
//! Nothing is set before [`init`] (tests).

use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::Core;

pub const JOBS_KEY: &str = "build_jobs";
const SCCACHE_SIZE: &str = "4G";

struct Pool {
    jobs: usize,
    running: usize,
    /// Read-write and non-blocking: holding it keeps the tokens in the fifo while no build has it open.
    fifo: Option<File>,
    vars: Vec<(&'static str, OsString)>,
}

static POOL: Mutex<Option<Pool>> = Mutex::new(None);

fn jobs(core: &Core) -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    core.db
        .setting::<usize>(JOBS_KEY)
        .ok()
        .flatten()
        .filter(|n| *n > 0)
        .unwrap_or(cores.saturating_sub(2))
        .clamp(1, 256)
}

/// Makes the jobserver and finds sccache. Called once at app start.
pub fn init(core: &Core) {
    let dir = crate::worktree::cache_dir(&core.data_dir).join("build");
    let mut pool = Pool {
        jobs: jobs(core),
        running: 0,
        fifo: None,
        vars: Vec::new(),
    };
    match open_fifo(&dir.join("jobserver")) {
        Ok((fifo, flags)) => {
            pool.fifo = Some(fifo);
            pool.vars.push(("CARGO_MAKEFLAGS", flags.into()));
            pool.refill();
        }
        Err(e) => tracing::warn!("build jobserver: {e:#}"),
    }
    match find_sccache(core.home.as_deref()) {
        Some(sccache) => pool.vars.extend([
            ("RUSTC_WRAPPER", sccache.into_os_string()),
            ("SCCACHE_DIR", dir.join("sccache").into_os_string()),
            ("SCCACHE_SERVER_UDS", dir.join("sccache.sock").into()),
            ("SCCACHE_CACHE_SIZE", SCCACHE_SIZE.into()),
            ("SCCACHE_ALLOW_INCREMENTAL", "1".into()),
        ]),
        None => tracing::info!("sccache not found: builds are not cached across worktrees"),
    }
    *POOL.lock().unwrap() = Some(pool);
}

/// Applies a changed `build_jobs`: at once when no command runs, else when the last one ends.
pub fn apply(core: &Core) {
    if let Some(pool) = POOL.lock().unwrap().as_mut() {
        pool.jobs = jobs(core);
        if pool.running == 0 {
            pool.refill();
        }
    }
}

/// The fifo at `path` and the `CARGO_MAKEFLAGS` value naming it.
fn open_fifo(path: &Path) -> anyhow::Result<(File, String)> {
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let name = path.to_str().unwrap_or_default();
    // The flags are split at whitespace.
    anyhow::ensure!(
        !name.is_empty() && !name.contains(char::is_whitespace),
        "unusable fifo path {path:?}"
    );
    if !std::fs::metadata(path).is_ok_and(|m| m.file_type().is_fifo()) {
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
        let _ = std::fs::remove_file(path);
        let made = std::process::Command::new("mkfifo").arg(path).status()?;
        anyhow::ensure!(made.success(), "mkfifo {path:?} failed");
    }
    let fifo = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    Ok((fifo, format!("--jobserver-auth=fifo:{name}")))
}

impl Pool {
    /// Empties the fifo and puts `jobs` tokens in.
    fn refill(&mut self) {
        let Some(fifo) = self.fifo.as_mut() else {
            return;
        };
        let mut buf = [0u8; 256];
        while matches!(fifo.read(&mut buf), Ok(n) if n > 0) {}
        if let Err(e) = fifo.write_all(&vec![b'+'; self.jobs]) {
            tracing::warn!("build jobserver: refill: {e}");
        }
    }
}

/// `sccache` on PATH or where Homebrew and cargo install it (an app started from the Dock has a short PATH).
fn find_sccache(home: Option<&Path>) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/opt/homebrew/bin".into(), "/usr/local/bin".into()])
        .chain(home.map(|h| h.join(".cargo/bin")))
        .map(|dir| dir.join("sccache"))
        .find(|p| p.is_file())
}

/// One running `bash` command. Dropping the last one refills the pool.
pub(crate) struct Running {
    counted: bool,
    pub vars: Vec<(&'static str, OsString)>,
}

pub(crate) fn enter() -> Running {
    match POOL.lock().unwrap().as_mut() {
        Some(pool) => {
            pool.running += 1;
            Running {
                counted: true,
                vars: pool.vars.clone(),
            }
        }
        None => Running {
            counted: false,
            vars: Vec::new(),
        },
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.counted {
            return;
        }
        if let Some(pool) = POOL.lock().unwrap().as_mut() {
            pool.running -= 1;
            if pool.running == 0 {
                pool.refill();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refill_leaves_exactly_jobs_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let (fifo, flags) = open_fifo(&dir.path().join("js")).unwrap();
        assert!(flags.starts_with("--jobserver-auth=fifo:/"));
        let mut pool = Pool {
            jobs: 3,
            running: 0,
            fifo: Some(fifo),
            vars: Vec::new(),
        };
        pool.refill();
        // A killed build took two tokens with it; the next refill restores three, not four.
        let mut two = [0u8; 2];
        pool.fifo.as_mut().unwrap().read_exact(&mut two).unwrap();
        pool.refill();
        let mut buf = [0u8; 16];
        assert_eq!(pool.fifo.as_mut().unwrap().read(&mut buf).unwrap(), 3);
    }

    #[test]
    fn a_path_with_a_space_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(open_fifo(&dir.path().join("Application Support/js")).is_err());
    }
}
