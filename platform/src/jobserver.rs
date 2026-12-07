//! A make jobserver that every build started under the app shares: cargo, rustc and sccache take their tokens
//! from the one named in `CARGO_MAKEFLAGS`. A fifo on Unix (the GNU make `fifo:` form, so the variable alone is
//! enough and no descriptor has to be inherited), a named semaphore on Windows (the `jobserver` crate).

use std::io;
use std::path::Path;

/// The most tokens a jobserver holds.
pub const MAX_TOKENS: usize = 256;

pub struct Jobserver(imp::Jobserver);

impl Jobserver {
    /// The jobserver of `dir` (where its fifo is kept, on systems where it is a file), with no token in it.
    pub fn open(dir: &Path) -> io::Result<Self> {
        imp::Jobserver::open(dir).map(Self)
    }

    /// The value of `CARGO_MAKEFLAGS` that names this jobserver.
    pub fn makeflags(&self) -> &str {
        self.0.makeflags()
    }

    /// Leaves exactly `tokens` tokens (at most [`MAX_TOKENS`]) in it, whatever was taken and not given back.
    pub fn refill(&mut self, tokens: usize) -> io::Result<()> {
        while self.0.try_take()? {}
        self.0.put(tokens.min(MAX_TOKENS))
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    use std::path::Path;

    pub struct Jobserver {
        /// Read-write and non-blocking: holding it keeps the tokens in the fifo while no build has it open.
        fifo: File,
        flags: String,
    }

    impl Jobserver {
        pub fn open(dir: &Path) -> io::Result<Self> {
            let path = dir.join("jobserver");
            // The flags are split at whitespace.
            let name = path
                .to_str()
                .filter(|n| !n.contains(char::is_whitespace))
                .ok_or_else(|| io::Error::other(format!("unusable fifo path {path:?}")))?;
            if !std::fs::metadata(&path).is_ok_and(|m| m.file_type().is_fifo()) {
                std::fs::create_dir_all(dir)?;
                let _ = std::fs::remove_file(&path);
                let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
                if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            let fifo = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)?;
            let mut js = Self {
                fifo,
                flags: format!("--jobserver-auth=fifo:{name}"),
            };
            while js.try_take()? {}
            Ok(js)
        }

        pub fn makeflags(&self) -> &str {
            &self.flags
        }

        pub fn try_take(&mut self) -> io::Result<bool> {
            let mut one = [0u8; 1];
            match self.fifo.read(&mut one) {
                Ok(n) => Ok(n > 0),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
                Err(e) => Err(e),
            }
        }

        pub fn put(&mut self, tokens: usize) -> io::Result<()> {
            self.fifo.write_all(&vec![b'+'; tokens])
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::path::Path;

    pub struct Jobserver {
        client: jobserver::Client,
        flags: String,
    }

    impl Jobserver {
        pub fn open(_dir: &Path) -> io::Result<Self> {
            let client = jobserver::Client::new(super::MAX_TOKENS)?;
            // The client tells its semaphore's name only to a command.
            let mut probe = std::process::Command::new("");
            client.configure(&mut probe);
            let flags = probe
                .get_envs()
                .find(|(k, _)| *k == "CARGO_MAKEFLAGS")
                .and_then(|(_, v)| v?.to_str().map(str::to_owned))
                .ok_or_else(|| io::Error::other("the jobserver did not name itself"))?;
            let mut js = Self { client, flags };
            while js.try_take()? {}
            Ok(js)
        }

        pub fn makeflags(&self) -> &str {
            &self.flags
        }

        pub fn try_take(&mut self) -> io::Result<bool> {
            Ok(match self.client.try_acquire()? {
                Some(token) => {
                    token.drop_without_releasing();
                    true
                }
                None => false,
            })
        }

        pub fn put(&mut self, tokens: usize) -> io::Result<()> {
            for _ in 0..tokens {
                self.client.release_raw()?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(js: &mut Jobserver) -> usize {
        let mut n = 0;
        while js.0.try_take().unwrap() {
            n += 1;
        }
        n
    }

    #[test]
    fn refill_leaves_exactly_the_tokens_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let mut js = Jobserver::open(dir.path()).unwrap();
        assert!(js.makeflags().contains("--jobserver-auth="));
        assert_eq!(count(&mut js), 0);
        js.refill(3).unwrap();
        // A killed build took two tokens with it; the next refill restores three, not four.
        assert!(js.0.try_take().unwrap() && js.0.try_take().unwrap());
        js.refill(3).unwrap();
        assert_eq!(count(&mut js), 3);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_path_with_a_space_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Jobserver::open(&dir.path().join("Application Support")).is_err());
    }
}
