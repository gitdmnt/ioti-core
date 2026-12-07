//! The credential store of the system (the `keyring` crate): the Keychain on macOS, the Credential Manager on
//! Windows, the Secret Service (GNOME Keyring, KWallet) over D-Bus elsewhere.
//!
//! An item is named by a service (the application's identifier) and an account, and holds a string. The
//! Credential Manager takes 2560 bytes for one item, less than a set of OAuth tokens: there a longer value is
//! split over several items and put together again on reading. The other stores take every value whole, in one
//! item, as they always did.

use std::io;

/// Whether this system has a credential store that can be used now: always on macOS and Windows; elsewhere when
/// a Secret Service answers on the session bus (a server or a bare window manager runs none).
pub fn available() -> bool {
    imp::available()
}

/// The secret of `account`; None when there is none.
pub fn get(service: &str, account: &str) -> io::Result<Option<String>> {
    match imp::LIMIT {
        Some(_) => read(&System(service), account),
        None => System(service).get(account),
    }
}

/// Makes `secret` the secret of `account`.
pub fn set(service: &str, account: &str, secret: &str) -> io::Result<()> {
    match imp::LIMIT {
        Some(limit) => write(&System(service), account, secret, limit),
        None => System(service).set(account, secret),
    }
}

/// Removes the secret of `account`. Nothing happens when there is none.
pub fn delete(service: &str, account: &str) -> io::Result<()> {
    match imp::LIMIT {
        Some(_) => remove(&System(service), account),
        None => System(service).delete(account),
    }
}

/// The items of one service, each a string under an account name.
trait Items {
    fn get(&self, account: &str) -> io::Result<Option<String>>;
    fn set(&self, account: &str, value: &str) -> io::Result<()>;
    /// Deleting an item that is not there is not an error.
    fn delete(&self, account: &str) -> io::Result<()>;
}

/// The store of the system, for the service named.
struct System<'a>(&'a str);

impl System<'_> {
    fn entry(&self, account: &str) -> io::Result<keyring::Entry> {
        keyring::Entry::new(self.0, account).map_err(io::Error::other)
    }
}

impl Items for System<'_> {
    fn get(&self, account: &str) -> io::Result<Option<String>> {
        match self.entry(account)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(io::Error::other(e)),
        }
    }

    fn set(&self, account: &str, value: &str) -> io::Result<()> {
        self.entry(account)?
            .set_password(value)
            .map_err(io::Error::other)
    }

    fn delete(&self, account: &str) -> io::Result<()> {
        match self.entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(io::Error::other(e)),
        }
    }
}

/// What the item of an account starts with when its value is in parts: `ioti-split:<set>:<count>` then names the
/// items `<account>#<set>.0` to `<account>#<set>.<count - 1>`. There are two sets (0 and 1), so that a new value
/// is written beside the old one.
const SPLIT: &str = "ioti-split:";

fn part(account: &str, set: u8, index: usize) -> String {
    format!("{account}#{set}.{index}")
}

/// The set and the count that `head`, the item of an account, names; None when it is a value itself.
fn parts(head: &str) -> Option<(u8, usize)> {
    let (set, count) = head.strip_prefix(SPLIT)?.split_once(':')?;
    Some((
        set.parse().ok().filter(|set| *set < 2)?,
        count.parse().ok()?,
    ))
}

/// `secret` in pieces of at most `limit` UTF-16 units (the unit the Credential Manager counts a password in),
/// cut between characters.
fn split(secret: &str, limit: usize) -> Vec<&str> {
    let mut pieces = Vec::new();
    let (mut start, mut units) = (0, 0);
    for (at, c) in secret.char_indices() {
        if units + c.len_utf16() > limit {
            pieces.push(&secret[start..at]);
            (start, units) = (at, 0);
        }
        units += c.len_utf16();
    }
    pieces.push(&secret[start..]);
    pieces
}

/// Deletes the parts of `set` from `first` on, as far as they go.
fn delete_parts(items: &impl Items, account: &str, set: u8, first: usize) -> io::Result<()> {
    for index in first.. {
        let name = part(account, set, index);
        if items.get(&name)?.is_none() {
            break;
        }
        items.delete(&name)?;
    }
    Ok(())
}

fn read(items: &impl Items, account: &str) -> io::Result<Option<String>> {
    let Some(head) = items.get(account)? else {
        return Ok(None);
    };
    let Some((set, count)) = parts(&head) else {
        return Ok(Some(head));
    };
    let mut value = String::new();
    for index in 0..count {
        let piece = items.get(&part(account, set, index))?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("part {index} of {count} is missing"),
            )
        })?;
        value.push_str(&piece);
    }
    Ok(Some(value))
}

fn write(items: &impl Items, account: &str, secret: &str, limit: usize) -> io::Result<()> {
    let pieces = split(secret, limit);
    let used = if pieces.len() == 1 {
        items.set(account, secret)?;
        None
    } else {
        // The parts go to the set the value there now does not use, and the account's item names them last:
        // a write that stops halfway leaves the old value whole.
        let old = items.get(account)?.as_deref().and_then(parts);
        let set = old.map_or(0, |(set, _)| 1 - set);
        for (index, piece) in pieces.iter().enumerate() {
            items.set(&part(account, set, index), piece)?;
        }
        delete_parts(items, account, set, pieces.len())?;
        items.set(account, &format!("{SPLIT}{set}:{}", pieces.len()))?;
        Some(set)
    };
    for set in [0, 1] {
        if Some(set) != used {
            delete_parts(items, account, set, 0)?;
        }
    }
    Ok(())
}

fn remove(items: &impl Items, account: &str) -> io::Result<()> {
    items.delete(account)?;
    for set in [0, 1] {
        delete_parts(items, account, set, 0)?;
    }
    Ok(())
}

#[cfg(windows)]
mod imp {
    /// One item takes 2560 bytes, and a password goes in as UTF-16.
    pub const LIMIT: Option<usize> = Some(1280);

    pub fn available() -> bool {
        true
    }
}

#[cfg(target_os = "macos")]
mod imp {
    pub const LIMIT: Option<usize> = None;

    pub fn available() -> bool {
        true
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::Items;

    pub const LIMIT: Option<usize> = None;

    /// Asks for an item nobody made: only a Secret Service can answer that there is none.
    pub fn available() -> bool {
        super::System("ioti-platform").get("probe").is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    /// A store in memory that takes `limit` UTF-16 units for one item, and fails every `set` once `sets_left`
    /// reaches zero.
    struct Memory {
        items: RefCell<BTreeMap<String, String>>,
        limit: usize,
        sets_left: Cell<usize>,
    }

    impl Memory {
        fn new(limit: usize) -> Self {
            Self {
                items: RefCell::default(),
                limit,
                sets_left: Cell::new(usize::MAX),
            }
        }

        fn names(&self) -> Vec<String> {
            self.items.borrow().keys().cloned().collect()
        }
    }

    impl Items for Memory {
        fn get(&self, account: &str) -> io::Result<Option<String>> {
            Ok(self.items.borrow().get(account).cloned())
        }

        fn set(&self, account: &str, value: &str) -> io::Result<()> {
            if self.sets_left.get() == 0 {
                return Err(io::Error::other("the store failed"));
            }
            self.sets_left.set(self.sets_left.get() - 1);
            assert!(value.encode_utf16().count() <= self.limit, "{value}");
            self.items
                .borrow_mut()
                .insert(account.to_owned(), value.to_owned());
            Ok(())
        }

        fn delete(&self, account: &str) -> io::Result<()> {
            self.items.borrow_mut().remove(account);
            Ok(())
        }
    }

    #[test]
    fn a_long_value_is_split_and_comes_back_whole() {
        let store = Memory::new(16);
        write(&store, "a", "short", 16).unwrap();
        assert_eq!(store.names(), ["a"]);
        assert_eq!(read(&store, "a").unwrap().as_deref(), Some("short"));
        assert_eq!(read(&store, "b").unwrap(), None);

        // 𝄞 takes two units: a piece must not end between them.
        let long = "0123456789abcde𝄞0123456789abcdef𝄞𝄞xyz";
        write(&store, "a", long, 16).unwrap();
        assert_eq!(store.names(), ["a", "a#0.0", "a#0.1", "a#0.2"]);
        assert_eq!(read(&store, "a").unwrap().as_deref(), Some(long));

        // The next long value goes beside it, and the old parts go away.
        let longer = long.repeat(2);
        write(&store, "a", &longer, 16).unwrap();
        assert_eq!(read(&store, "a").unwrap().as_deref(), Some(&*longer));
        assert!(store.names().iter().all(|name| !name.starts_with("a#0.")));
        write(&store, "a", long, 16).unwrap();
        assert_eq!(store.names(), ["a", "a#0.0", "a#0.1", "a#0.2"]);

        write(&store, "a", "short again", 16).unwrap();
        assert_eq!(store.names(), ["a"]);
        write(&store, "a", long, 16).unwrap();
        remove(&store, "a").unwrap();
        assert!(store.names().is_empty());
        remove(&store, "a").unwrap();
    }

    #[test]
    fn a_write_that_fails_halfway_keeps_the_old_value() {
        let store = Memory::new(16);
        for old in ["old", "an old long value"] {
            write(&store, "a", old, 16).unwrap();
            // Enough for the two parts, not for the item that names them.
            store.sets_left.set(2);
            assert!(write(&store, "a", "a new and longer value", 16).is_err());
            assert_eq!(read(&store, "a").unwrap().as_deref(), Some(old));
            store.sets_left.set(usize::MAX);
            // What the failed write left is gone after the next one.
            write(&store, "a", "new", 16).unwrap();
            assert_eq!(store.names(), ["a"]);
        }
    }

    #[test]
    fn a_missing_part_is_an_error() {
        let store = Memory::new(16);
        write(&store, "a", "a long value in two parts", 16).unwrap();
        store.delete("a#0.1").unwrap();
        assert_eq!(
            read(&store, "a").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    /// Only the Credential Manager is tried for real: it is the store with the limit, and it never asks the user
    /// (the Keychain may).
    #[cfg(windows)]
    #[test]
    fn the_credential_manager_takes_a_value_over_its_limit() {
        let service = format!("ioti-platform.test.{}", std::process::id());
        assert!(available());
        assert_eq!(get(&service, "account").unwrap(), None);
        let long = "{\"token\":\"".to_owned() + &"x𝄞".repeat(3000) + "\"}";
        set(&service, "account", &long).unwrap();
        assert_eq!(get(&service, "account").unwrap().as_deref(), Some(&*long));
        set(&service, "account", "short").unwrap();
        assert_eq!(get(&service, "account").unwrap().as_deref(), Some("short"));
        assert_eq!(System(&service).get("account#0.0").unwrap(), None);
        set(&service, "account", &long).unwrap();
        delete(&service, "account").unwrap();
        assert_eq!(get(&service, "account").unwrap(), None);
        assert_eq!(System(&service).get("account#0.0").unwrap(), None);
        delete(&service, "account").unwrap();
    }
}
