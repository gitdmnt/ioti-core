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
/// `HERNESS_KEYCHAIN=1`/`0` forces it on/off.
pub(crate) fn system() -> Option<std::sync::Arc<dyn Secrets>> {
    #[cfg(target_os = "macos")]
    if use_keychain(
        std::env::var("HERNESS_KEYCHAIN").ok().as_deref(),
        cfg!(debug_assertions),
    ) {
        return Some(std::sync::Arc::new(Keychain));
    }
    None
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
struct Keychain;

#[cfg(target_os = "macos")]
impl Keychain {
    const SERVICE: &str = "com.naot.myherness";

    fn entry(account: &str) -> Result<keyring::Entry> {
        Ok(keyring::Entry::new(Self::SERVICE, account)?)
    }
}

#[cfg(target_os = "macos")]
impl Secrets for Keychain {
    fn get(&self, account: &str) -> Result<Option<String>> {
        match Self::entry(account)?.get_password() {
            Ok(s) => Ok(Some(s)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("reading {account} from the Keychain: {e}")),
        }
    }

    fn set(&self, account: &str, secret: &str) -> Result<()> {
        Self::entry(account)?
            .set_password(secret)
            .map_err(|e| anyhow::anyhow!("saving {account} to the Keychain: {e}"))
    }

    fn delete(&self, account: &str) -> Result<()> {
        match Self::entry(account)?.delete_credential() {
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
