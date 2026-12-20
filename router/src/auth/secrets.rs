//! Secret storage for `AuthStore`: API keys and OAuth tokens live here, metadata stays in the JSON file.

use anyhow::Result;

/// Keychain-style secret store keyed by account name.
pub(crate) trait Secrets: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<String>>;
    fn set(&self, account: &str, secret: &str) -> Result<()>;
    /// Deleting a missing account is not an error.
    fn delete(&self, account: &str) -> Result<()>;
}

/// The credential store of the system (the Keychain on macOS, the Credential Manager on Windows, a Secret
/// Service elsewhere), or `None` to keep secrets in the private credentials file (see `wanted`). `service` is
/// the service name of the items (the app identifier).
pub(crate) fn system(service: &str) -> Option<std::sync::Arc<dyn Secrets>> {
    if wanted() {
        return keychain(service);
    }
    None
}

/// Whether secrets go to the credential store of the system. Debug builds skip it: the Keychain lets in, without
/// asking, only the code that made an item, and code whose certificate Apple did not issue (a self-signed one
/// too) is known there by its hash (the `cdhash:` entry of the item's partition list), which each rebuild
/// changes. `HARNESS_KEYCHAIN=1`/`0` forces it on/off.
pub(crate) fn wanted() -> bool {
    use_keychain(
        crate::env_var("HARNESS_KEYCHAIN").as_deref(),
        cfg!(debug_assertions),
    )
}

/// The credential store of the system, whatever the build; `None` where the system has none
/// (`ioti_platform::secrets::available`).
pub(crate) fn keychain(service: &str) -> Option<std::sync::Arc<dyn Secrets>> {
    ioti_platform::secrets::available()
        .then(|| std::sync::Arc::new(Keychain(service.to_string())) as std::sync::Arc<dyn Secrets>)
}

pub(crate) fn use_keychain(env: Option<&str>, debug: bool) -> bool {
    match env {
        Some("1") => true,
        Some("0") => false,
        _ => !debug,
    }
}

/// The items of one service in the credential store of the system.
struct Keychain(String);

impl Secrets for Keychain {
    fn get(&self, account: &str) -> Result<Option<String>> {
        ioti_platform::secrets::get(&self.0, account)
            .map_err(|e| anyhow::anyhow!("reading {account} from the Keychain: {e}"))
    }

    fn set(&self, account: &str, secret: &str) -> Result<()> {
        ioti_platform::secrets::set(&self.0, account, secret)
            .map_err(|e| anyhow::anyhow!("saving {account} to the Keychain: {e}"))
    }

    fn delete(&self, account: &str) -> Result<()> {
        ioti_platform::secrets::delete(&self.0, account)
            .map_err(|e| anyhow::anyhow!("deleting {account} from the Keychain: {e}"))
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
