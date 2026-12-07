use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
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
    fn signal(&self, signal: i32) {
        // ESRCH: the group is gone already.
        unsafe {
            libc::killpg(self.pgid as libc::pid_t, signal);
        }
    }

    pub fn terminate(&self) {
        self.signal(libc::SIGTERM)
    }

    pub fn kill(&self) {
        self.signal(libc::SIGKILL)
    }
}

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
    child: tokio::process::Child,
    pgid: u32,
}

impl AsyncTree {
    pub fn spawn(mut command: tokio::process::Command) -> io::Result<Self> {
        let child = command.process_group(0).kill_on_drop(true).spawn()?;
        let pgid = child.id().expect("not waited for yet");
        Ok(Self { child, pgid })
    }

    pub fn handle(&self) -> Handle {
        Handle { pgid: self.pgid }
    }

    pub async fn output(self) -> io::Result<Output> {
        self.child.wait_with_output().await
    }
}
