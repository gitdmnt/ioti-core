//! Starting other programs: commands that open no console window, `bash`, and process trees that end together
//! (a process group on Unix; a job object on Windows, through the `process-wrap` crate), and their resident memory.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::atomic::AtomicU64;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

#[cfg(unix)]
#[path = "process/unix.rs"]
mod imp;
#[cfg(windows)]
#[path = "process/windows.rs"]
mod imp;

/// `Command::new(program)` that opens no console window (a windowed Windows app would flash one for every
/// console program it starts). Every command of IOTI starts here.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    imp::quiet(&mut command);
    command
}

/// [`command`] for tokio.
pub fn async_command(program: impl AsRef<OsStr>) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    imp::quiet_async(&mut command);
    command
}

/// The `bash` to run commands with: the one on `PATH`; on Windows the one of Git for Windows (found next to
/// `git` on `PATH` or where its installer puts it), never the WSL launcher in `System32`.
pub fn bash() -> &'static Path {
    static BASH: LazyLock<PathBuf> = LazyLock::new(imp::find_bash);
    &BASH
}

/// Where `program` is on `PATH` (the `which` crate): a file that can be run, on Windows also with one of the
/// extensions of `PATHEXT` (`.exe`, `.cmd`) added. None when there is none.
pub fn find(program: impl AsRef<OsStr>) -> Option<PathBuf> {
    which::which(program).ok()
}

/// Every place `program` is on `PATH`, in the order of `PATH` ([`find`] gives the first). A program that stands
/// before another of its name on `PATH` looks here for the one behind it.
pub fn find_all(program: impl AsRef<OsStr>) -> Vec<PathBuf> {
    which::which_all(program)
        .map(Iterator::collect)
        .unwrap_or_default()
}

/// Writes `body` as a bash script that starts by its path like a program, and returns that path: `path` itself
/// on Unix (a `#!` line, mode 755); on Windows, where a script is no program, `path` with `.cmd` added, a
/// launcher that gives the script at `path` to [`bash`]. Tests put it in the place of a real program.
pub fn script(path: &Path, body: &str) -> io::Result<PathBuf> {
    imp::script(path, body)
}

/// Whether a process with this id runs.
pub fn alive(pid: u32) -> bool {
    imp::alive(pid)
}

/// The signal that ended the process; None when it exited by itself, and always on Windows.
pub fn exit_signal(status: &ExitStatus) -> Option<i32> {
    imp::exit_signal(status)
}

/// Ends a [`Tree`] or an [`AsyncTree`] from anywhere, also while another thread waits for it.
#[derive(Clone)]
pub struct TreeHandle(imp::Handle);

impl TreeHandle {
    /// The process id of the command at the head of the tree; on Unix also the id of its process group.
    pub fn id(&self) -> u32 {
        self.0.id()
    }

    /// Asks every process of the tree to end (TERM). Windows has no such request: there this is [`kill`](Self::kill).
    pub fn terminate(&self) {
        self.0.terminate()
    }

    /// Ends every process of the tree at once. Nothing happens when they are gone already.
    pub fn kill(&self) {
        self.0.kill()
    }
}

/// Trees to end together, as when the app quits. A tree stays in the set while a process of it runs, also one
/// the command left in the background after it ended (in its process group on Unix; on Windows the job ends with
/// its tree, see [`AsyncTree`]). A process that left the group (`setsid`) is not followed.
pub struct TreeSet(Mutex<Vec<imp::Kept>>);

impl TreeSet {
    pub const fn new() -> Self {
        Self(Mutex::new(Vec::new()))
    }

    fn trees(&self) -> std::sync::MutexGuard<'_, Vec<imp::Kept>> {
        let mut trees = self.0.lock().unwrap_or_else(|e| e.into_inner());
        trees.retain(|t| t.get().is_some());
        trees
    }

    pub fn insert(&self, tree: &TreeHandle) {
        self.trees().push(tree.0.keep());
    }

    /// The [ids](TreeHandle::id) of the trees in the set that still run.
    pub fn ids(&self) -> Vec<u32> {
        self.trees().iter().map(imp::Kept::id).collect()
    }

    /// Ends every tree of the set and empties it: TERM, and KILL for what is left `grace` later (or as soon as all
    /// are gone). Blocks the thread for up to `grace`.
    pub fn kill_all(&self, grace: Duration) {
        let trees: Vec<imp::Handle> = std::mem::take(&mut *self.trees())
            .iter()
            .filter_map(imp::Kept::get)
            .collect();
        for tree in &trees {
            tree.terminate();
        }
        let start = std::time::Instant::now();
        while trees.iter().any(imp::Handle::alive) && start.elapsed() < grace {
            std::thread::sleep(Duration::from_millis(20));
        }
        for tree in &trees {
            tree.kill();
        }
    }
}

impl Default for TreeSet {
    fn default() -> Self {
        Self::new()
    }
}

/// A command and everything it starts, as one tree. Dropping it kills what is left of the tree.
pub struct Tree(imp::Tree);

impl Tree {
    /// Starts `command` at the head of a tree of its own.
    pub fn spawn(command: Command) -> io::Result<Self> {
        imp::Tree::spawn(command, None).map(Self)
    }

    /// [`spawn`](Self::spawn), and the tree ends when this process ends in any way (a crash, a kill): on Unix a
    /// watcher inside the tree then sends it TERM and, `grace` later, KILL; on Windows the system kills the job.
    pub fn spawn_tied(command: Command, grace: Duration) -> io::Result<Self> {
        imp::Tree::spawn(command, Some(grace)).map(Self)
    }

    /// The process id of the command.
    pub fn id(&self) -> u32 {
        self.0.id()
    }

    pub fn handle(&self) -> TreeHandle {
        TreeHandle(self.0.handle())
    }

    /// Waits until the command itself has ended, then kills what it left running.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.0.wait()
    }
}

/// [`Tree`] for tokio. The command is killed when this is dropped; on Windows the rest of its tree too, also when
/// [`output`](Self::output) returns, while on Unix what the command left in the background goes on.
pub struct AsyncTree(imp::AsyncTree);

impl AsyncTree {
    /// Starts `command` at the head of a tree of its own.
    pub fn spawn(command: tokio::process::Command) -> io::Result<Self> {
        imp::AsyncTree::spawn(command).map(Self)
    }

    pub fn handle(&self) -> TreeHandle {
        TreeHandle(self.0.handle())
    }

    /// Waits for the command to end and collects what it wrote to the stdout and stderr that were piped.
    pub async fn output(self) -> io::Result<Output> {
        self.0.output(None).await
    }

    /// [`output`](Self::output), keeping in `peak` the largest resident memory (RSS) in bytes the tree was seen
    /// with: the sum over its processes, looked at every 200 ms (macOS only), or the peak `wait4` gives for the
    /// command and the descendants it waited for, as the largest of them (Unix). It is kept as it goes, so it
    /// holds what was seen also when this future is dropped (a timeout, a cancel). Left as it is on Windows.
    pub async fn output_measured(self, peak: &AtomicU64) -> io::Result<Output> {
        self.0.output(Some(peak)).await
    }
}

/// This process's resident memory (RSS) in bytes; None where it is not read (Windows, and Unix but macOS and
/// Linux).
pub fn resident_memory() -> Option<u64> {
    imp::resident(std::process::id())
}

/// Reads a pipe to its end; nothing when there is no pipe.
async fn drain(pipe: Option<impl tokio::io::AsyncRead + Unpin>) -> io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut all = Vec::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_end(&mut all).await?;
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;

    /// A command whose background `sleep` holds the write end of the pipe returned: reading reaches the end
    /// only once the whole tree is gone.
    fn lingering() -> (Command, std::io::PipeReader) {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut c = command(bash());
        c.args(["-c", "sleep 30 & sleep 30"])
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(Stdio::null());
        (c, reader)
    }

    fn ends_soon(mut reader: std::io::PipeReader) {
        let start = Instant::now();
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the tree lived on"
        );
    }

    #[test]
    fn killing_the_handle_ends_the_whole_tree() {
        let (c, reader) = lingering();
        let mut tree = Tree::spawn_tied(c, Duration::from_secs(1)).unwrap();
        assert!(alive(tree.id()));
        let handle = tree.handle();
        let waiter = std::thread::spawn(move || tree.wait());
        std::thread::sleep(Duration::from_millis(300));
        handle.kill();
        assert!(!waiter.join().unwrap().unwrap().success());
        ends_soon(reader);
    }

    #[test]
    fn the_end_of_the_command_ends_what_it_left_running() {
        let (reader, writer) = std::io::pipe().unwrap();
        let mut c = command(bash());
        c.args(["-c", "sleep 30 & exit 7"])
            .stdin(Stdio::null())
            .stdout(writer)
            .stderr(Stdio::null());
        let mut tree = Tree::spawn(c).unwrap();
        let status = tree.wait().unwrap();
        assert_eq!(status.code(), Some(7));
        assert_eq!(exit_signal(&status), None);
        ends_soon(reader);
    }

    #[test]
    fn dropping_a_tree_kills_it() {
        let (c, reader) = lingering();
        drop(Tree::spawn(c).unwrap());
        ends_soon(reader);
    }

    #[tokio::test]
    async fn an_async_tree_gives_its_output_and_dies_with_its_handle() {
        let mut c = async_command(bash());
        c.args(["-c", "echo out; echo err >&2; exit 3"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let out = AsyncTree::spawn(c).unwrap().output().await.unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "out");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "err");

        let mut c = async_command(bash());
        c.args(["-c", "sleep 30 & sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let tree = AsyncTree::spawn(c).unwrap();
        let handle = tree.handle();
        let start = Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            handle.kill();
        });
        let out = tree.output().await.unwrap();
        assert!(!out.status.success());
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the tree lived on"
        );
    }

    /// Runs `script` with bash in a measured tree and returns its peak in MiB.
    #[cfg(unix)]
    async fn peak_mb(script: &str) -> u64 {
        let mut c = async_command(bash());
        c.args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let peak = AtomicU64::new(0);
        let out = AsyncTree::spawn(c)
            .unwrap()
            .output_measured(&peak)
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        peak.load(std::sync::atomic::Ordering::Relaxed) >> 20
    }

    /// Holds `mb` MiB for `secs` seconds: a string grown once to that length, zero-filled (a string of one repeated
    /// letter is copied and then compressed by macOS, which moves its peak).
    #[cfg(unix)]
    fn hold(mb: u64, secs: f64) -> String {
        format!(
            "perl -e 'my $x; vec($x, {mb} * 1048576 - 1, 8) = 1; select(undef, undef, undef, {secs})'"
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_measured_tree_keeps_its_peak_memory() {
        assert!(peak_mb("true").await < 50);
        // A descendant bash waits for, gone before the group is first looked at: `wait4`'s peak.
        let mb = peak_mb(&format!("{}; true", hold(100, 0.0))).await;
        assert!((100..150).contains(&mb), "{mb}");
        // A command that holds its memory a while.
        let mb = peak_mb(&hold(100, 1.0)).await;
        assert!((100..150).contains(&mb), "{mb}");
        assert!(resident_memory().is_some_and(|b| b > 1 << 20));
    }

    /// Two processes side by side count together (the group's sum); `wait4` alone would see one of them. Under
    /// memory pressure macOS compresses the idle pages between two looks, so the sum is only above one of them.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_measured_tree_sums_the_processes_running_side_by_side() {
        let h = hold(100, 1.0);
        let mb = peak_mb(&format!("{h} & {h} & wait")).await;
        assert!((130..300).contains(&mb), "{mb}");
    }

    /// An async tree dropped before the command ends kills the command and reaps it (no zombie is left).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dropped_async_tree_kills_and_reaps_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        let mut c = async_command(bash());
        c.args(["-c", "echo $$ > pid; exec sleep 30"])
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let tree = AsyncTree::spawn(c).unwrap();
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        drop(tree);
        let start = Instant::now();
        // `alive` still sees a zombie: gone means reaped too.
        while alive(pid) {
            assert!(start.elapsed() < Duration::from_secs(10), "not reaped");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn a_pid_that_ended_is_not_alive() {
        let mut child = command(bash()).args(["-c", "exit 0"]).spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!alive(pid));
        assert!(alive(std::process::id()));
    }

    /// What a command left in the background lives on after it ended, in the set, until `kill_all` ends it: by
    /// TERM, or by KILL `grace` later for a process that ignores TERM.
    #[cfg(unix)]
    #[tokio::test]
    async fn kill_all_ends_what_the_commands_left_in_the_background() {
        let set = TreeSet::new();
        let mut c = async_command(bash());
        c.args([
            "-c",
            "nohup sleep 30 >/dev/null 2>&1 & echo $!; (trap '' TERM; exec sleep 30) >/dev/null 2>&1 & echo $!",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let tree = AsyncTree::spawn(c).unwrap();
        let id = tree.handle().id();
        set.insert(&tree.handle());
        let out = tree.output().await.unwrap();
        assert!(out.status.success());
        let pids: Vec<u32> = String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(|p| p.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        assert!(pids.iter().all(|&p| alive(p)));
        assert_eq!(set.ids(), [id]);

        let start = Instant::now();
        set.kill_all(Duration::from_millis(300));
        assert!(start.elapsed() >= Duration::from_millis(300));
        // Gone means reaped too, by the system now that their parent is gone.
        while pids.iter().any(|&p| alive(p)) {
            assert!(start.elapsed() < Duration::from_secs(10), "lived on");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(set.ids().is_empty());
    }

    #[test]
    fn a_script_starts_by_its_path_with_arguments_input_and_status() {
        let dir = tempfile::tempdir().unwrap();
        let body = "read line\necho \"$# $1 $line\"\nexit 5";
        let program = script(&dir.path().join("stand in"), body).unwrap();
        let mut child = command(&program)
            .args(["one", "two"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), b"typed\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2 one typed");
        assert_eq!(out.status.code(), Some(5));
    }

    #[test]
    fn a_program_is_found_on_path_or_not_at_all() {
        assert!(find("cargo").is_some_and(|path| path.is_file()));
        assert_eq!(find("no-such-program-anywhere"), None);
        // Every place, the first one first.
        assert_eq!(find_all("cargo").first(), find("cargo").as_ref());
        assert!(find_all("no-such-program-anywhere").is_empty());
    }
}
