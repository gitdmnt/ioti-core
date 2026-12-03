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
/// `HARNESS_KEYCHAIN=1`/`0` forces it on/off. `service` is the Keychain service name (the app identifier).
pub(crate) fn system(service: &str) -> Option<std::sync::Arc<dyn Secrets>> {
    #[cfg(target_os = "macos")]
    if use_keychain(
        crate::env_var("HARNESS_KEYCHAIN").as_deref(),
        cfg!(debug_assertions),
    ) {
        return Some(std::sync::Arc::new(Keychain(service.to_string())));
    }
    let _ = service;
    None
}

/// The macOS Keychain in every build, for the sign-ins of `AuthStore::sign_in`: their tokens reach external
/// accounts (mail, calendars), and the 0600 credentials file is readable by the bots' shell. `None` elsewhere.
pub(crate) fn keychain(service: &str) -> Option<std::sync::Arc<dyn Secrets>> {
    #[cfg(target_os = "macos")]
    return Some(std::sync::Arc::new(Keychain(service.to_string())));
    #[cfg(not(target_os = "macos"))]
    {
        let _ = service;
        None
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
struct Keychain(String);

#[cfg(target_os = "macos")]
impl Keychain {
    fn entry(&self, account: &str) -> Result<keyring::Entry> {
        Ok(keyring::Entry::new(&self.0, account)?)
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

/// Copies each of `accounts` that `from` has and `to` lacks; `from` keeps its items. Returns the copied accounts.
pub(crate) fn copy(
    from: &dyn Secrets,
    to: &dyn Secrets,
    accounts: &[String],
) -> Result<Vec<String>> {
    let mut copied = Vec::new();
    for account in accounts {
        if to.get(account)?.is_some() {
            continue;
        }
        if let Some(secret) = from.get(account)? {
            to.set(account, &secret)?;
            copied.push(account.clone());
        }
    }
    Ok(copied)
}

/// In-process store for tests and `AuthStore::in_memory`.
#[derive(Default)]
pub(crate) struct MemSecrets(pub std::sync::Mutex<std::collections::BTreeMap<String, String>>);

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
