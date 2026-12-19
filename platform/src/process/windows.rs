use std::any::Any;
use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Weak};
use std::time::Duration;

use process_wrap::std::JobObjectHandle;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE, STILL_ACTIVE};
use windows::Win32::System::JobObjects::{
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
    QueryInformationJobObject,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

pub fn quiet(command: &mut Command) {
    command.creation_flags(CREATE_NO_WINDOW.0);
}

pub fn quiet_async(command: &mut tokio::process::Command) {
    command.creation_flags(CREATE_NO_WINDOW.0);
}

/// `bin\bash.exe` of Git for Windows (the one that sets up the MSYS environment), else another `bash.exe` on
/// `PATH` that is not the WSL launcher, else `bash` for the error to name.
pub fn find_bash() -> PathBuf {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    // git.exe is in `cmd`, `bin` or `mingw64\bin` of the installation.
    let beside_git = dirs
        .iter()
        .filter(|dir| dir.join("git.exe").is_file())
        .flat_map(|dir| dir.ancestors().skip(1).take(2));
    let installed = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .flat_map(|root| {
            let root = PathBuf::from(root);
            [root.join("Git"), root.join("Programs").join("Git")]
        });
    let of_git = beside_git
        .map(Path::to_path_buf)
        .chain(installed)
        .map(|git| git.join("bin").join("bash.exe"));
    let system = std::env::var_os("SystemRoot").map(PathBuf::from);
    let on_path = dirs
        .iter()
        .filter(|dir| !system.as_ref().is_some_and(|s| dir.starts_with(s)))
        .map(|dir| dir.join("bash.exe"));
    of_git
        .chain(on_path)
        .find(|bash| bash.is_file())
        .unwrap_or_else(|| "bash".into())
}

/// `%~dpn0` is the launcher's own path without its `.cmd`: the script. `%*` hands on the arguments, and the
/// exit status of bash is the launcher's, as it is its last command.
pub fn script(path: &Path, body: &str) -> io::Result<PathBuf> {
    std::fs::write(path, format!("{body}\n"))?;
    let mut launcher = path.as_os_str().to_owned();
    launcher.push(".cmd");
    let launcher = PathBuf::from(launcher);
    let bash = crate::process::bash().display();
    std::fs::write(&launcher, format!("@\"{bash}\" \"%~dpn0\" %*\r\n"))?;
    Ok(launcher)
}

pub fn alive(pid: u32) -> bool {
    match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => {
            let mut code = 0;
            let got = unsafe { GetExitCodeProcess(process, &mut code) };
            let _ = unsafe { CloseHandle(process) };
            got.is_ok() && code == STILL_ACTIVE.0 as u32
        }
        // Another user's process is there.
        Err(e) => e.code() == E_ACCESSDENIED,
    }
}

pub fn exit_signal(_status: &ExitStatus) -> Option<i32> {
    None
}

/// Not read on Windows.
pub fn resident(_pid: u32) -> Option<u64> {
    None
}

/// The job object the command was started in. The system kills the job when its last handle closes, which is
/// also when this process ends.
#[derive(Clone)]
pub struct Handle {
    job: Arc<JobObjectHandle>,
    id: u32,
}

impl Handle {
    fn new(job: &JobObjectHandle, id: u32) -> Self {
        Self {
            job: Arc::new(job.clone()),
            id,
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    /// A process of the job runs.
    pub fn alive(&self) -> bool {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: `info` is a writable JOBOBJECT_BASIC_ACCOUNTING_INFORMATION of the size given.
        let got = unsafe {
            QueryInformationJobObject(
                Some(HANDLE(self.job.as_handle().as_raw_handle())),
                JobObjectBasicAccountingInformation,
                (&raw mut info).cast(),
                std::mem::size_of_val(&info) as u32,
                None,
            )
        };
        got.is_ok() && info.ActiveProcesses > 0
    }

    pub fn terminate(&self) {
        self.kill()
    }

    pub fn kill(&self) {
        let _ = self.job.terminate(1);
    }

    /// What a `TreeSet` keeps: a weak reference, so the job still closes (and is killed) when the tree and its
    /// handles are dropped.
    pub fn keep(&self) -> Kept {
        Kept {
            job: Arc::downgrade(&self.job),
            id: self.id,
        }
    }
}

pub struct Kept {
    job: Weak<JobObjectHandle>,
    id: u32,
}

impl Kept {
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The kept job, while a handle to it is held and a process of it runs.
    pub fn get(&self) -> Option<Handle> {
        let job = self.job.upgrade()?;
        let handle = Handle { job, id: self.id };
        handle.alive().then_some(handle)
    }
}

fn no_job() -> io::Error {
    io::Error::other("the command was not started in a job object")
}

pub struct Tree {
    child: Box<dyn process_wrap::std::ChildWrapper>,
    handle: Handle,
    waited: bool,
}

impl Tree {
    pub fn spawn(command: Command, _tied: Option<Duration>) -> io::Result<Self> {
        use process_wrap::std::{
            CommandWrap, CreationFlags, JobObject, JobObjectChild, KillOnDrop,
        };
        let child = CommandWrap::from(command)
            .wrap(CreationFlags(CREATE_NO_WINDOW.0))
            .wrap(KillOnDrop)
            .wrap(JobObject)
            .spawn()?;
        let job = (&*child as &dyn Any)
            .downcast_ref::<JobObjectChild>()
            .ok_or_else(no_job)?
            .job_handle()
            .clone();
        let handle = Handle::new(&job, child.id());
        Ok(Self {
            child,
            handle,
            waited: false,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        // The wrapper's own `wait` goes on until the job is empty; the one inside waits for the command.
        let status = self.child.inner_mut().wait();
        if !self.waited {
            self.waited = true;
            self.handle.kill();
        }
        status
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if !self.waited {
            self.handle.kill();
        }
    }
}

pub struct AsyncTree {
    child: Box<dyn process_wrap::tokio::ChildWrapper>,
    handle: Handle,
}

impl AsyncTree {
    pub fn spawn(command: tokio::process::Command) -> io::Result<Self> {
        use process_wrap::tokio::{
            CommandWrap, CreationFlags, JobObject, JobObjectChild, KillOnDrop,
        };
        let child = CommandWrap::from(command)
            .wrap(CreationFlags(CREATE_NO_WINDOW.0))
            .wrap(KillOnDrop)
            .wrap(JobObject)
            .spawn()?;
        let job = (&*child as &dyn Any)
            .downcast_ref::<JobObjectChild>()
            .ok_or_else(no_job)?
            .job_handle()
            .clone();
        let handle = Handle::new(&job, child.id().unwrap_or_default());
        Ok(Self { child, handle })
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// The memory is not measured here: `peak` stays as it is.
    pub async fn output(mut self, _peak: Option<&AtomicU64>) -> io::Result<Output> {
        let (stdout, stderr) = (self.child.stdout().take(), self.child.stderr().take());
        // The wrapper's own `wait` goes on until the job is empty; the one inside waits for the command.
        let (status, stdout, stderr) = tokio::join!(
            self.child.inner_mut().wait(),
            crate::process::drain(stdout),
            crate::process::drain(stderr)
        );
        self.handle.kill();
        Ok(Output {
            status: status?,
            stdout: stdout?,
            stderr: stderr?,
        })
    }
}
