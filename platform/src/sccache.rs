//! An sccache server of one's own: sccache starts one server for all its clients and finds it by an address in
//! the environment. An app that gives its builds a cache of their own names an address of its own too, or its
//! builds would go through the server (and the cache) the user's own builds started.

use std::ffi::OsString;
use std::path::Path;

/// The environment variable, and its value, that send sccache to the server of `dir` (a directory only one
/// instance of the app uses): `SCCACHE_SERVER_UDS`, a socket in `dir`, on Unix; `SCCACHE_SERVER_PORT` on
/// Windows, where sccache listens on TCP only. The port is made from `dir`, the same at every start, one of
/// 20000 to 39999 (below the ports Windows hands out by itself): two directories may get the same one, and then
/// share a server.
pub fn server(dir: &Path) -> (&'static str, OsString) {
    if cfg!(windows) {
        ("SCCACHE_SERVER_PORT", port(dir).to_string().into())
    } else {
        ("SCCACHE_SERVER_UDS", dir.join("sccache.sock").into())
    }
}

/// FNV-1a over the path: the same on every build and Rust version.
fn port(dir: &Path) -> u16 {
    let mut hash: u32 = 0x811c9dc5;
    for byte in dir.as_os_str().as_encoded_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x01000193);
    }
    20000 + (hash % 20000) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_directory_has_a_server_of_its_own() {
        let (a, b) = (Path::new("data/one/build"), Path::new("data/two/build"));
        assert_eq!(server(a), server(a));
        assert_ne!(server(a).1, server(b).1);
        assert!((20000..40000).contains(&port(a)));
    }
}
