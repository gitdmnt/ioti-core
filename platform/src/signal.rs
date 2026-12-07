//! The requests to quit a system sends a process: INT, TERM and HUP on Unix; Ctrl+C, Ctrl+Break and a closed
//! console on Windows.

use std::io;

/// Listens for requests to quit. Needs a tokio runtime.
pub struct Quit(imp::Quit);

impl Quit {
    pub fn new() -> io::Result<Self> {
        imp::Quit::new().map(Self)
    }

    /// Returns at each request.
    pub async fn recv(&mut self) {
        self.0.recv().await
    }
}

#[cfg(unix)]
mod imp {
    use tokio::signal::unix::{Signal, SignalKind, signal};

    pub struct Quit {
        int: Signal,
        term: Signal,
        hup: Signal,
    }

    impl Quit {
        pub fn new() -> std::io::Result<Self> {
            Ok(Self {
                int: signal(SignalKind::interrupt())?,
                term: signal(SignalKind::terminate())?,
                hup: signal(SignalKind::hangup())?,
            })
        }

        pub async fn recv(&mut self) {
            tokio::select! {
                _ = self.int.recv() => {}
                _ = self.term.recv() => {}
                _ = self.hup.recv() => {}
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use tokio::signal::windows::{CtrlBreak, CtrlC, CtrlClose, ctrl_break, ctrl_c, ctrl_close};

    pub struct Quit {
        c: CtrlC,
        brk: CtrlBreak,
        close: CtrlClose,
    }

    impl Quit {
        pub fn new() -> std::io::Result<Self> {
            Ok(Self {
                c: ctrl_c()?,
                brk: ctrl_break()?,
                close: ctrl_close()?,
            })
        }

        pub async fn recv(&mut self) {
            tokio::select! {
                _ = self.c.recv() => {}
                _ = self.brk.recv() => {}
                _ = self.close.recv() => {}
            }
        }
    }
}
