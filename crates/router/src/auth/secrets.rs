//! Secret storage for `AuthStore`: API keys and OAuth tokens live here, metadata stays in the JSON file.

use anyhow::Result;

/// Keychain-style secret store keyed by account name.
pub(crate) trait Secrets: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<String>>;
    fn set(&self, account: &str, secret: &str) -> Result<()>;
    /// Deleting a missing account is not an error.
    fn delete(&self, account: &str) -> Result<()>;
}

/// The macOS Keychain, or `None` to keep secrets in the 0600 credentials file. Debug builds skip
/// the Keychain (each rebuild changes the code signature, so access prompts never stick);
/// `HARNESS_KEYCHAIN=1`/`0` forces it on/off.
pub(crate) fn system() -> Option<std::sync::Arc<dyn Secrets>> {
    #[cfg(target_os = "macos")]
    if use_keychain(
        crate::env_var("HARNESS_KEYCHAIN").as_deref(),
        cfg!(debug_assertions),
    ) {
        return Some(std::sync::Arc::new(Renamed {
            new: Keychain(Keychain::SERVICE),
            old: Keychain(Keychain::OLD_SERVICE),
        }));
    }
    None
}

/// Items under a renamed service: read from `old` when `new` lacks them, copy them over, and
/// delete the old item only after the copy was written. ponytail: drop after one release.
#[cfg(any(target_os = "macos", test))]
pub(crate) struct Renamed<N, O> {
    pub new: N,
    pub old: O,
}

#[cfg(any(target_os = "macos", test))]
impl<N: Secrets, O: Secrets> Secrets for Renamed<N, O> {
    fn get(&self, account: &str) -> Result<Option<String>> {
        if let Some(s) = self.new.get(account)? {
            return Ok(Some(s));
        }
        // The old item is best-effort: an unreadable one counts as missing.
        let Some(s) = self.old.get(account).ok().flatten() else {
            return Ok(None);
        };
        match self.new.set(account, &s) {
            Ok(()) => {
                if let Err(e) = self.old.delete(account) {
                    tracing::warn!("{e:#}");
                }
            }
            Err(e) => tracing::warn!("keeping the old Keychain item: {e:#}"),
        }
        Ok(Some(s))
    }

    fn set(&self, account: &str, secret: &str) -> Result<()> {
        self.new.set(account, secret)
    }

    /// Both, so a deleted secret does not come back from the old service.
    fn delete(&self, account: &str) -> Result<()> {
        self.new.delete(account)?;
        let _ = self.old.delete(account);
        Ok(())
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn use_keychain(env: Option<&str>, debug: bool) -> bool {
    match env {
        Some("1") => true,
        Some("0") => false,
        _ => !debug,
    }
}

#[cfg(target_os = "macos")]
struct Keychain(&'static str);

#[cfg(target_os = "macos")]
impl Keychain {
    const SERVICE: &str = "com.naot.myharness";
    /// Service of the misspelled identifier, read by `Renamed`.
    const OLD_SERVICE: &str = "com.naot.myherness";

    fn entry(&self, account: &str) -> Result<keyring::Entry> {
        Ok(keyring::Entry::new(self.0, account)?)
    }
}

#[cfg(target_os = "macos")]
impl Secrets for Keychain {
    fn get(&self, account: &str) -> Result<Option<String>> {
        match self.entry(account)?.get_password() {
            Ok(s) => Ok(Some(s)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("reading {account} from the Keychain: {e}")),
        }
    }

    fn set(&self, account: &str, secret: &str) -> Result<()> {
        self.entry(account)?
            .set_password(secret)
            .map_err(|e| anyhow::anyhow!("saving {account} to the Keychain: {e}"))
    }

    fn delete(&self, account: &str) -> Result<()> {
        match self.entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(anyhow::anyhow!("deleting {account} from the Keychain: {e}")),
        }
    }
}

/// In-process store for tests.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MemSecrets(pub std::sync::Mutex<std::collections::BTreeMap<String, String>>);

#[cfg(test)]
impl Secrets for MemSecrets {
    fn get(&self, account: &str) -> Result<Option<String>> {
        Ok(self.0.lock().unwrap().get(account).cloned())
    }

    fn set(&self, account: &str, secret: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(account.to_string(), secret.to_string());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<()> {
        self.0.lock().unwrap().remove(account);
        Ok(())
    }
}

#[cfg(test)]
impl<T: Secrets> Secrets for std::sync::Arc<T> {
    fn get(&self, account: &str) -> Result<Option<String>> {
        (**self).get(account)
    }

    fn set(&self, account: &str, secret: &str) -> Result<()> {
        (**self).set(account, secret)
    }

    fn delete(&self, account: &str) -> Result<()> {
        (**self).delete(account)
    }
}

/// Store whose writes fail, for tests.
#[cfg(test)]
pub(crate) struct ReadOnly;

#[cfg(test)]
impl Secrets for ReadOnly {
    fn get(&self, _: &str) -> Result<Option<String>> {
        Ok(None)
    }

    fn set(&self, account: &str, _: &str) -> Result<()> {
        anyhow::bail!("saving {account}: denied")
    }

    fn delete(&self, _: &str) -> Result<()> {
        Ok(())
    }
}
