//! Everything of IOTI that differs between operating systems, behind one API.
//!
//! The other crates (ioti-router, ioti-core, ioti-discord and the app) hold no `cfg(unix)`, `cfg(windows)` or
//! `cfg(target_os)` and name no `std::os::unix` or `std::os::windows`: what differs lives here, written once for
//! each system (the `unix.rs` and `windows.rs` of a module) or taken from a crate that already does so.
//!
//! - [`dirs`]: the home, data and cache directories.
//! - [`fs`]: symbolic links, permissions, owners, hard links, copy-on-write copies, paths without `\\?\`.
//! - [`process`]: commands without a console window, `bash`, programs on `PATH`, process trees that end together,
//!   resident memory.
//! - [`jobserver`]: the make jobserver all builds share.
//! - [`sccache`]: the name of an sccache server of one's own.
//! - [`signal`]: the requests to quit a system sends.
//! - [`locale`]: the user's language and time zone.
//! - [`notification`]: the name of the system's notification sound.
//! - [`secrets`]: the credential store (Keychain, Credential Manager, Secret Service).

// This is the crate the rule sends everyone else to.
#![allow(clippy::disallowed_methods)]

pub mod dirs;
pub mod fs;
pub mod jobserver;
pub mod locale;
pub mod notification;
pub mod process;
pub mod sccache;
pub mod secrets;
pub mod signal;
