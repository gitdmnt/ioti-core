use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub fn quiet(_command: &mut Command) {}

pub fn quiet_async(_command: &mut tokio::process::Command) {}

pub fn find_bash() -> PathBuf {
    "bash".into()
}

pub fn script(path: &Path, body: &str) -> io::Result<PathBuf> {
    std::fs::write(path, format!("#!/usr/bin/env bash\n{body}\n"))?;
    crate::fs::set_executable(path)?;
    Ok(path.to_path_buf())
}

pub fn alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

pub fn exit_signal(status: &ExitStatus) -> Option<i32> {
    status.signal()
}

/// The process group whose leader is the command.
#[derive(Clone, Copy)]
pub struct Handle {
    pgid: u32,
}

impl Handle {
    fn signal(&self, signal: i32) -> bool {
        // ESRCH: the group is gone already.
        unsafe { libc::killpg(self.pgid as libc::pid_t, signal) == 0 }
    }

    pub fn id(&self) -> u32 {
        self.pgid
    }

    /// A process of the group runs (or is a zombie not reaped yet).
    pub fn alive(&self) -> bool {
        self.signal(0)
    }

    pub fn terminate(&self) {
        self.signal(libc::SIGTERM);
    }

    pub fn kill(&self) {
        self.signal(libc::SIGKILL);
    }

    /// What a `TreeSet` keeps: the group's id.
    pub fn keep(&self) -> Kept {
        *self
    }

    /// The kept group, while it is there.
    pub fn get(&self) -> Option<Handle> {
        self.alive().then_some(*self)
    }
}

pub type Kept = Handle;

/// The watcher of a tied tree: a process in the group that reads a pipe whose write end only this process holds
/// (closed on exec in every other child). When this process ends in any way, the pipe closes and the watcher ends
/// the group. It ignores TERM, so a `terminate` leaves it to the KILL that follows the command's end.
struct Tie {
    watcher: Child,
    _lifeline: ChildStdin,
}

fn watch(pgid: u32, grace: Duration) -> io::Result<Tie> {
    let mut watcher = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "trap '' TERM INT HUP; /bin/cat >/dev/null; kill -TERM 0; /bin/sleep {}; kill -KILL 0",
            grace.as_secs()
        ))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(pgid as i32)
        .spawn()?;
    let lifeline = watcher.stdin.take().expect("piped");
    Ok(Tie {
        watcher,
        _lifeline: lifeline,
    })
}

pub struct Tree {
    child: Child,
    tie: Option<Tie>,
    waited: bool,
}

impl Tree {
    pub fn spawn(mut command: Command, tied: Option<Duration>) -> io::Result<Self> {
        let child = command.process_group(0).spawn()?;
        let mut tree = Self {
            child,
            tie: None,
            waited: false,
        };
        if let Some(grace) = tied {
            // An error drops the tree, which kills the command.
            tree.tie = Some(watch(tree.id(), grace)?);
        }
        Ok(tree)
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn handle(&self) -> Handle {
        Handle { pgid: self.id() }
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait();
        if !self.waited {
            self.waited = true;
            self.handle().kill();
            if let Some(mut tie) = self.tie.take() {
                let _ = tie.watcher.wait();
            }
        }
        status
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if !self.waited {
            self.handle().kill();
            let _ = self.wait();
        }
    }
}

pub struct AsyncTree {
    pgid: u32,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    reaper: Reaper,
}

impl AsyncTree {
    /// Started through std, as the command is reaped by `Reaper` (for the peak `wait4` reports), not by tokio.
    pub fn spawn(mut command: tokio::process::Command) -> io::Result<Self> {
        let mut child = command.as_std_mut().process_group(0).spawn()?;
        let pgid = child.id();
        // From here, an error drops the reaper, which kills the command.
        let reaper = Reaper::new(pgid);
        let stdout = child
            .stdout
            .take()
            .map(tokio::process::ChildStdout::from_std)
            .transpose()?;
        let stderr = child
            .stderr
            .take()
            .map(tokio::process::ChildStderr::from_std)
            .transpose()?;
        Ok(Self {
            pgid,
            stdout,
            stderr,
            reaper,
        })
    }

    pub fn handle(&self) -> Handle {
        Handle { pgid: self.pgid }
    }

    /// With `peak`, keeps there the largest of the group's summed resident memory, looked at every
    /// `SAMPLE_EVERY`, and the `wait4` peak.
    pub async fn output(mut self, peak: Option<&AtomicU64>) -> io::Result<Output> {
        let (stdout, stderr) = (self.stdout.take(), self.stderr.take());
        let done = async {
            tokio::join!(
                crate::process::drain(stdout),
                crate::process::drain(stderr),
                self.reaper.wait()
            )
        };
        let sample = async {
            let Some(peak) = peak else {
                return std::future::pending().await;
            };
            loop {
                if let Some(bytes) = group_resident(self.pgid) {
                    peak.fetch_max(bytes, Ordering::Relaxed);
                }
                tokio::time::sleep(SAMPLE_EVERY).await;
            }
        };
        let (stdout, stderr, waited) = tokio::select! {
            r = done => r,
            never = sample => never,
        };
        let (status, max_rss) = waited?;
        if let Some(peak) = peak {
            peak.fetch_max(max_rss, Ordering::Relaxed);
        }
        Ok(Output {
            status,
            stdout: stdout?,
            stderr: stderr?,
        })
    }
}

/// How often a running command's process group is looked at for its resident memory.
const SAMPLE_EVERY: Duration = Duration::from_millis(200);

/// `ru_maxrss` of `wait4` is in bytes on macOS, in KiB elsewhere.
const MAXRSS_UNIT: u64 = if cfg!(target_os = "macos") { 1 } else { 1024 };

pub fn resident(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: the buffer is a `proc_taskinfo` of `size` bytes, which `PROC_PIDTASKINFO` fills.
        let n = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTASKINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        // SAFETY: zeroed, and filled when `n == size`.
        (n == size).then(|| unsafe { info.assume_init() }.pti_resident_size)
    }
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        Some(pages * page.max(0) as u64)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// The resident memory of the processes in the process group `pgid`, summed; read on macOS only.
fn group_resident(pgid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        /// `PROC_PGRP_ONLY` of `<sys/proc_info.h>` (not in the libc crate).
        const PROC_PGRP_ONLY: u32 = 2;
        let mut pids = vec![0 as libc::pid_t; 256];
        loop {
            let bytes = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
            // SAFETY: the buffer holds `bytes` bytes of pids.
            let n = unsafe {
                libc::proc_listpids(PROC_PGRP_ONLY, pgid, pids.as_mut_ptr().cast(), bytes)
            };
            if n < 0 {
                return None;
            }
            // A full buffer may have cut the list: look again with a larger one.
            if n < bytes {
                pids.truncate(n as usize / std::mem::size_of::<libc::pid_t>());
                break;
            }
            pids.resize(pids.len() * 2, 0);
        }
        Some(
            pids.iter()
                .filter(|&&p| p > 0)
                .filter_map(|&p| resident(p as u32))
                .sum(),
        )
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pgid;
        None
    }
}

type Waited = io::Result<(ExitStatus, u64)>;

/// Reaps the child `pid` on a blocking thread from the start, which gives its exit status and peak resident memory
/// in bytes (`ru_maxrss` of `wait4`: the largest of the child and the descendants it waited for, not their sum).
/// Dropped before the child is reaped, it kills the child (as tokio's `kill_on_drop`); the thread still reaps it.
struct Reaper {
    pid: libc::pid_t,
    /// True once the child is reaped: its pid may belong to another process from then on.
    reaped: Arc<Mutex<bool>>,
    waiting: tokio::task::JoinHandle<Waited>,
}

impl Reaper {
    fn new(pid: u32) -> Self {
        let pid = pid as libc::pid_t;
        let reaped = Arc::new(Mutex::new(false));
        let r = reaped.clone();
        Self {
            pid,
            reaped,
            waiting: tokio::task::spawn_blocking(move || wait_peak(pid, &r)),
        }
    }

    async fn wait(&mut self) -> Waited {
        (&mut self.waiting).await.map_err(io::Error::other)?
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        let reaped = self.reaped.lock().unwrap_or_else(|e| e.into_inner());
        if !*reaped {
            // SAFETY: not reaped yet, so the pid is still the child's (a zombie at worst).
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
    }
}

fn wait_peak(pid: libc::pid_t, reaped: &Mutex<bool>) -> Waited {
    // Waits for the end without reaping, so `Reaper::drop` never kills a pid that was given to another process.
    loop {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: `info` is a writable siginfo_t.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if r == 0 {
            break;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    let mut reaped = reaped.lock().unwrap_or_else(|e| e.into_inner());
    let mut status = 0;
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    loop {
        // SAFETY: `status` and `usage` are writable.
        let r = unsafe { libc::wait4(pid, &mut status, 0, usage.as_mut_ptr()) };
        if r == pid {
            break;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    *reaped = true;
    // SAFETY: filled by wait4.
    let max = unsafe { usage.assume_init() }.ru_maxrss.max(0) as u64;
    Ok((ExitStatus::from_raw(status), max * MAXRSS_UNIT))
}
