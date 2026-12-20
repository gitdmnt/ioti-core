//! OWNER: RouterAuth. API keys (env + stored) and subscription OAuth credentials with refresh.

mod anthropic;
mod antigravity_cli;
mod codex;
pub mod codex_version;
mod copilot;
mod env;
pub(crate) mod oauth;
pub(crate) mod secrets;
mod signin;
mod xai;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::future::BoxFuture;
use secrets::Secrets;
use serde::{Deserialize, Serialize};

use crate::{Content, Context, Message, Model, StreamOptions};

pub(crate) use anthropic::user_agent as anthropic_user_agent;
pub(crate) use antigravity_cli::user_agent as antigravity_user_agent;
pub(crate) use codex::{account_id as codex_account_id, user_agent as codex_user_agent};
pub(crate) use copilot::cli_user_agent as copilot_user_agent;
pub(crate) use oauth::Net;
pub use signin::{SignInRequest, SignInStatus};

/// Refresh OAuth access tokens expiring within this window.
const REFRESH_SKEW_MS: i64 = 60_000;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct OAuthProviderInfo {
    pub id: &'static str,
    pub name: &'static str,
    /// Shown before starting the login when set.
    pub warning: Option<&'static str>,
}

/// Subscription logins supported by `AuthStore::login`. `id` equals the catalog provider id.
pub const OAUTH_PROVIDERS: &[OAuthProviderInfo] = &[
    OAuthProviderInfo {
        id: "anthropic",
        name: "Claude Pro/Max",
        warning: None,
    },
    OAuthProviderInfo {
        id: "openai-codex",
        name: "ChatGPT Plus/Pro (Codex)",
        warning: None,
    },
    OAuthProviderInfo {
        id: "github-copilot",
        name: "GitHub Copilot",
        warning: None,
    },
    OAuthProviderInfo {
        id: "antigravity-cli",
        name: "Antigravity CLI",
        warning: Some(
            "This provider uses Google's Antigravity CLI. Google's guidance on third-party coding agents is inconsistent.",
        ),
    },
    OAuthProviderInfo {
        id: "xai-oauth",
        name: "xAI Grok (SuperGrok / X Premium+)",
        warning: None,
    },
];

/// Logins that were dropped (Gemini CLI with omp 19.1.0; Google Antigravity, whose terms forbid
/// third-party sign-in, with omp 19.7.0). Their stored credentials are ignored on load.
const RETIRED_PROVIDERS: &[&str] = &["google-gemini-cli", "google-antigravity"];

fn display_name(provider: &str) -> &str {
    OAUTH_PROVIDERS
        .iter()
        .find(|p| p.id == provider)
        .map_or(provider, |p| p.name)
}

/// Host UI for interactive logins (bridged to the webview by the app).
pub trait LoginUi: Send + Sync {
    /// Open the authorization page in the user's browser.
    fn open_url(&self, url: &str);
    /// Show a device-flow user code and the page where it is entered.
    fn show_device_code(&self, code: &str, url: &str);
    /// Ask for text (pasted redirect URL / code, Copilot enterprise host). `Err` = cancelled.
    /// The future may be dropped early when the browser callback wins; the UI should close the prompt then.
    fn prompt<'a>(&'a self, message: &'a str) -> BoxFuture<'a, Result<String>>;
}

/// What RouterCore needs to authenticate one request.
#[derive(Clone, Debug, Default)]
pub struct ResolvedAuth {
    /// Provider API key (sent the provider's native way, e.g. `x-api-key` for Anthropic).
    pub api_key: Option<String>,
    /// OAuth access token sent as `Authorization: Bearer`.
    pub bearer: Option<String>,
    /// Extra headers required by the credential (e.g. Claude OAuth beta, Codex account id, Copilot editor headers).
    pub headers: BTreeMap<String, String>,
    /// Endpoint override required by the credential (e.g. Copilot enterprise host, Codex backend).
    /// Replaces `Model::base_url`; the wire path (`/responses`, `/chat/completions`, `/v1/messages`) is appended as usual.
    pub base_url: Option<String>,
    /// Claude Pro/Max OAuth: must be sent as its own first system block, before the caller's system blocks.
    pub system_prefix: Option<String>,
    /// Claude Pro/Max OAuth: prepend to every tool name on the wire (definitions and history) and strip from returned tool calls.
    pub tool_prefix: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    Oauth,
    ApiKey,
    Env,
}

/// One configured credential, without secrets.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CredentialStatus {
    pub provider: String,
    pub source: CredentialSource,
    /// Set for `Env`.
    pub env_var: Option<String>,
    pub email: Option<String>,
    /// OAuth access-token expiry, unix ms (refreshed automatically).
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub(crate) struct OAuthCred {
    /// Empty in the credentials file when secrets live in the Keychain.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub access: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub refresh: String,
    /// unix ms
    pub expires: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// GitHub Enterprise domain (Copilot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enterprise_url: Option<String>,
    /// Plan-specific API endpoint (Copilot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_endpoint: Option<String>,
}

/// With a secret store, the file keeps provider ids and metadata only: API key values are empty
/// and OAuth `access`/`refresh` are omitted. Non-empty secrets in the file are legacy and get migrated.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Stored {
    #[serde(default)]
    api_keys: BTreeMap<String, String>,
    #[serde(default)]
    oauth: BTreeMap<String, OAuthCred>,
    /// The items of `sign_in` when they live in this file (`signin::Signins::File`), by item name; `None`
    /// marks one deleted, so the store of earlier builds is not read for it again.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    signins: BTreeMap<String, Option<String>>,
}

/// All secrets, stored as one Keychain item so a signed build prompts at most once.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct SecretBlob {
    #[serde(default)]
    api_keys: BTreeMap<String, String>,
    #[serde(default)]
    oauth: BTreeMap<String, Tokens>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Tokens {
    access: String,
    refresh: String,
}

/// Account of the single Keychain item holding `SecretBlob` JSON.
const SECRETS_ACCOUNT: &str = "credentials";

/// Per-provider items written by earlier versions; migrated into `SECRETS_ACCOUNT`.
fn legacy_accounts(provider: &str) -> [String; 2] {
    [format!("{provider}:api_key"), format!("{provider}:oauth")]
}

/// Every Keychain account `stored` may use: the single item and the per-provider items of earlier versions.
fn keychain_accounts(stored: &Stored) -> Vec<String> {
    let mut accounts = vec![SECRETS_ACCOUNT.to_string()];
    for p in stored.api_keys.keys().chain(stored.oauth.keys()) {
        accounts.extend(legacy_accounts(p));
    }
    accounts.sort();
    accounts.dedup();
    accounts
}

fn save_blob(secrets: &dyn Secrets, blob: &SecretBlob) -> Result<()> {
    if blob == &SecretBlob::default() {
        secrets.delete(SECRETS_ACCOUNT)
    } else {
        secrets.set(SECRETS_ACCOUNT, &serde_json::to_string(blob)?)
    }
}

impl Stored {
    /// Fills secrets from `secrets`, moving any found in the file or in legacy per-provider items
    /// into the single item. Entries without a secret are dropped. Returns whether the file needs rewriting.
    fn load_secrets(&mut self, secrets: &dyn Secrets) -> Result<bool> {
        let saved: SecretBlob = match secrets.get(SECRETS_ACCOUNT)? {
            Some(json) => {
                serde_json::from_str(&json).context("Keychain credentials item is corrupt")?
            }
            None => SecretBlob::default(),
        };
        // Legacy items are best-effort: unreadable ones count as missing.
        let legacy = |account: &str| secrets.get(account).ok().flatten();
        let mut legacy_found = Vec::new();
        let mut dirty = false;
        for (p, key) in &mut self.api_keys {
            if !key.is_empty() {
                dirty = true;
            } else if let Some(k) = saved.api_keys.get(p) {
                key.clone_from(k);
            } else if let Some(k) = legacy(&legacy_accounts(p)[0]) {
                *key = k;
                legacy_found.push(legacy_accounts(p)[0].clone());
            }
        }
        for (p, c) in &mut self.oauth {
            if !c.access.is_empty() || !c.refresh.is_empty() {
                dirty = true;
            } else if let Some(t) = saved.oauth.get(p) {
                (c.access, c.refresh) = (t.access.clone(), t.refresh.clone());
            } else if let Some(t) = legacy(&legacy_accounts(p)[1])
                .and_then(|json| serde_json::from_str::<Tokens>(&json).ok())
            {
                (c.access, c.refresh) = (t.access, t.refresh);
                legacy_found.push(legacy_accounts(p)[1].clone());
            }
        }
        let n = self.api_keys.len() + self.oauth.len();
        self.api_keys.retain(|_, k| !k.is_empty());
        self.oauth
            .retain(|_, c| !(c.access.is_empty() && c.refresh.is_empty()));
        let blob = self.secret_blob();
        if blob != saved {
            save_blob(secrets, &blob)?;
        }
        for account in legacy_found {
            let _ = secrets.delete(&account);
        }
        Ok(dirty || n != self.api_keys.len() + self.oauth.len())
    }

    fn secret_blob(&self) -> SecretBlob {
        SecretBlob {
            api_keys: self.api_keys.clone(),
            oauth: (self.oauth.iter())
                .map(|(p, c)| {
                    (
                        p.clone(),
                        Tokens {
                            access: c.access.clone(),
                            refresh: c.refresh.clone(),
                        },
                    )
                })
                .collect(),
        }
    }

    fn without_secrets(&self) -> Stored {
        let mut s = self.clone();
        s.api_keys.values_mut().for_each(String::clear);
        for c in s.oauth.values_mut() {
            c.access.clear();
            c.refresh.clear();
        }
        s
    }
}

type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct AuthStore {
    path: Option<PathBuf>,
    /// Where secrets persist; `None` keeps them in the file (no OS secret store).
    secrets: Option<Arc<dyn Secrets>>,
    stored: Mutex<Stored>,
    refresh_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Where `sign_in` keeps its items; `None` when it wants the credential store of the system and there is none.
    signins: Option<signin::Signins>,
    /// `signins` items read so far, by account (`None` = signed out).
    signed: Mutex<HashMap<String, Option<signin::SignedIn>>>,
    pub(crate) agy: Arc<crate::antigravity_cli::Sessions>,
    pub(crate) net: Net,
    env: EnvFn,
}

impl AuthStore {
    /// Credentials file inside the app data dir (private to the user); secrets go to the credential store of
    /// the system (the Keychain on macOS) in release builds (see `secrets::system`), under the service name
    /// `keychain_service`. Sign-ins (`sign_in`) go where the other secrets go (`signin::Signins::new`).
    pub fn open(path: &Path, keychain_service: &str) -> Result<Self> {
        let mut store = Self::open_with(path, secrets::system(keychain_service))?;
        store.signins =
            signin::Signins::new(secrets::wanted(), secrets::keychain(keychain_service));
        Ok(store)
    }

    /// Copies this app's Keychain items from service `from` to service `to` (an identifier change);
    /// the items under `from` stay. `file` is the credentials file, read for the providers that may
    /// still have per-provider items. Returns the copied accounts; nothing when the Keychain is not in use.
    pub fn copy_keychain(file: &Path, from: &str, to: &str) -> Result<Vec<String>> {
        let (Some(old), Some(new)) = (secrets::system(from), secrets::system(to)) else {
            return Ok(Vec::new());
        };
        let stored: Stored = match std::fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("credentials file {} is corrupt", file.display()))?,
            Err(_) => Stored::default(),
        };
        secrets::copy(&*old, &*new, &keychain_accounts(&stored))
    }

    fn open_with(path: &Path, secrets: Option<Arc<dyn Secrets>>) -> Result<Self> {
        let mut stored: Stored = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
                format!(
                    "credentials file {} is corrupt; fix or delete it",
                    path.display()
                )
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Stored::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        // Credentials of retired providers have no models left; the next save drops them from disk too.
        stored
            .oauth
            .retain(|p, _| !RETIRED_PROVIDERS.contains(&p.as_str()));
        stored
            .api_keys
            .retain(|p, _| !RETIRED_PROVIDERS.contains(&p.as_str()));
        match &secrets {
            Some(sec) => {
                if stored.load_secrets(&**sec)? {
                    write_private(path, &serde_json::to_vec_pretty(&stored.without_secrets())?)
                        .with_context(|| format!("saving credentials to {}", path.display()))?;
                }
            }
            // Entries stripped by a Keychain-backed build are unusable without the Keychain.
            None => {
                stored.api_keys.retain(|_, k| !k.is_empty());
                stored
                    .oauth
                    .retain(|_, c| !(c.access.is_empty() && c.refresh.is_empty()));
            }
        }
        Ok(Self::new(Some(path.to_path_buf()), secrets, stored))
    }

    /// Unpersisted store for tests; reads the process environment like `open`. Sign-ins stay in memory.
    pub fn in_memory() -> Self {
        let mut store = Self::new(None, None, Stored::default());
        store.signins = signin::Signins::new(false, None);
        store
    }

    fn new(path: Option<PathBuf>, secrets: Option<Arc<dyn Secrets>>, stored: Stored) -> Self {
        // Each conversation's Antigravity CLI session, next to the credentials file.
        let agy = path
            .as_deref()
            .and_then(Path::parent)
            .map(|dir| dir.join("antigravity-cli-sessions"));
        Self {
            path,
            secrets,
            stored: Mutex::new(stored),
            refresh_locks: Mutex::default(),
            signins: None,
            signed: Mutex::default(),
            agy: Arc::new(crate::antigravity_cli::Sessions::new(agy)),
            net: Net::new(),
            env: Arc::new(|k| std::env::var(k).ok()),
        }
    }

    #[cfg(test)]
    fn with_env(mut self, vars: &[(&str, &str)]) -> Self {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        self.env = Arc::new(move |k| vars.get(k).cloned());
        self
    }

    pub fn set_api_key(&self, provider: &str, key: &str) -> Result<()> {
        let key = key.trim();
        if key.is_empty() {
            bail!("API key for {provider} is empty");
        }
        self.update(|s| {
            s.api_keys.insert(provider.to_string(), key.to_string());
        })
    }

    /// Drops the stored API key and OAuth login of `provider`. Env vars are untouched.
    pub fn remove(&self, provider: &str) -> Result<()> {
        self.update(|s| {
            s.api_keys.remove(provider);
            s.oauth.remove(provider);
        })?;
        if provider == "antigravity-cli" {
            self.agy.clear();
        }
        Ok(())
    }

    /// Deletes the kept Antigravity CLI sessions of every conversation but those `session_ids` name (the
    /// `StreamOptions::session_id` of the conversations that still exist).
    pub fn retain_agy_sessions(&self, session_ids: impl IntoIterator<Item = String>) {
        self.agy.retain(session_ids);
    }

    pub fn status(&self) -> Vec<CredentialStatus> {
        let mut out = Vec::new();
        {
            let s = self.stored.lock().unwrap();
            for (provider, c) in &s.oauth {
                out.push(CredentialStatus {
                    provider: provider.clone(),
                    source: CredentialSource::Oauth,
                    env_var: None,
                    email: c.email.clone(),
                    expires_at: Some(c.expires),
                });
            }
            for provider in s.api_keys.keys() {
                out.push(CredentialStatus {
                    provider: provider.clone(),
                    source: CredentialSource::ApiKey,
                    env_var: None,
                    email: None,
                    expires_at: None,
                });
            }
        }
        for provider in env::providers() {
            if let Some((var, _)) = env::lookup(provider, &*self.env) {
                out.push(CredentialStatus {
                    provider: provider.to_string(),
                    source: CredentialSource::Env,
                    env_var: Some(var.to_string()),
                    email: None,
                    expires_at: None,
                });
            }
        }
        out
    }

    /// Interactive subscription login for one of `OAUTH_PROVIDERS`; replaces any previous login.
    pub async fn login(&self, provider: &str, ui: &dyn LoginUi) -> Result<()> {
        let net = &self.net;
        let cred = match provider {
            "anthropic" => anthropic::login(net, ui).await,
            "openai-codex" => codex::login(net, ui).await,
            "github-copilot" => copilot::login(net, ui).await,
            "antigravity-cli" => antigravity_cli::login(ui).await,
            "xai-oauth" => xai::login(net, ui).await,
            _ => bail!("{provider} has no subscription login; add an API key instead"),
        }
        .map_err(|e| anyhow!("{} login failed: {e:#}", display_name(provider)))?;
        self.update(|s| {
            s.oauth.insert(provider.to_string(), cred);
        })
    }

    /// Whether `resolve` can find credentials for `model` without a network call (OAuth login, stored or env API key,
    /// or a local endpoint). Used to limit model pickers to what Settings has configured.
    pub fn has_credentials(&self, model: &Model) -> bool {
        let p = model.provider.as_str();
        {
            let s = self.stored.lock().unwrap();
            if s.oauth.contains_key(p) || s.api_keys.contains_key(p) {
                return true;
            }
        }
        env::lookup(p, &*self.env).is_some() || is_local(&model.base_url)
    }

    /// Refreshes expired OAuth tokens. Errors name the provider and the fix (e.g. "log in to Claude again").
    pub async fn resolve(&self, model: &Model) -> Result<ResolvedAuth> {
        let p = model.provider.as_str();
        if let Some(cred) = self.oauth_fresh(p).await? {
            return Ok(from_oauth(p, &cred));
        }
        let stored = self.stored.lock().unwrap().api_keys.get(p).cloned();
        if let Some(key) = stored {
            return Ok(from_key(p, key));
        }
        if let Some((_, key)) = env::lookup(p, &*self.env) {
            return Ok(from_key(p, key));
        }
        if is_local(&model.base_url) {
            return Ok(ResolvedAuth::default());
        }
        let vars = env::vars(p);
        let mut fix = Vec::new();
        if OAUTH_PROVIDERS.iter().any(|o| o.id == p) {
            fix.push(format!("log in to {} in Settings", display_name(p)));
        }
        fix.push(format!("add an API key for {p} in Settings"));
        if !vars.is_empty() {
            fix.push(format!("set {}", vars.join(" or ")));
        }
        bail!("no credentials for provider {p}: {}", fix.join(", or "))
    }

    /// Bare secret for `provider` (web search/fetch services): env var first, then a stored API key,
    /// then a fresh OAuth access token. `None` when nothing is configured or the refresh failed.
    pub async fn credential(&self, provider: &str) -> Option<String> {
        if let Some((_, key)) = env::lookup(provider, &*self.env) {
            return Some(key);
        }
        let stored = self.stored.lock().unwrap().api_keys.get(provider).cloned();
        if stored.is_some() {
            return stored;
        }
        self.oauth_fresh(provider)
            .await
            .ok()
            .flatten()
            .map(|c| c.access)
            .filter(|a| !a.trim().is_empty())
    }

    /// Fresh OAuth credential for `provider`, refreshing (single-flight) when it expires within 60 s.
    pub(crate) async fn oauth_fresh(&self, provider: &str) -> Result<Option<OAuthCred>> {
        let Some(cred) = self.oauth_cred(provider) else {
            return Ok(None);
        };
        if !expiring(&cred) {
            return Ok(Some(cred));
        }
        let lock = self
            .refresh_locks
            .lock()
            .unwrap()
            .entry(provider.to_string())
            .or_default()
            .clone();
        let _guard = lock.lock().await;
        // Another caller may have refreshed (or logged out) while we waited.
        let Some(cred) = self.oauth_cred(provider) else {
            return Ok(None);
        };
        if !expiring(&cred) {
            return Ok(Some(cred));
        }
        let net = &self.net;
        let refreshed = match provider {
            "anthropic" => anthropic::refresh(net, &cred).await,
            "openai-codex" => codex::refresh(net, &cred).await,
            "github-copilot" => Ok(copilot::refresh(&cred)),
            "antigravity-cli" => antigravity_cli::refresh(net, &cred).await,
            "xai-oauth" => xai::refresh(net, &cred).await,
            _ => Err(anyhow!("unknown OAuth provider")),
        }
        .map_err(|e| {
            anyhow!(
                "{} ({provider}): token refresh failed: {e:#}. Log in to {} again in Settings.",
                display_name(provider),
                display_name(provider)
            )
        })?;
        self.update(|s| {
            s.oauth.insert(provider.to_string(), refreshed.clone());
        })?;
        Ok(Some(refreshed))
    }

    pub(crate) fn oauth_cred(&self, provider: &str) -> Option<OAuthCred> {
        self.stored.lock().unwrap().oauth.get(provider).cloned()
    }

    fn update(&self, f: impl FnOnce(&mut Stored)) -> Result<()> {
        let mut s = self.stored.lock().unwrap();
        let before = (self.path.is_some() && self.secrets.is_some()).then(|| s.secret_blob());
        f(&mut s);
        let Some(path) = &self.path else {
            return Ok(());
        };
        let on_disk = match (&self.secrets, before) {
            (Some(sec), Some(before)) => {
                let blob = s.secret_blob();
                if blob != before {
                    save_blob(&**sec, &blob)?;
                }
                s.without_secrets()
            }
            _ => s.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&on_disk)?;
        write_private(path, &bytes)
            .with_context(|| format!("saving credentials to {}", path.display()))
    }

    #[cfg(test)]
    pub(crate) fn insert_oauth(&self, provider: &str, cred: OAuthCred) {
        self.update(|s| {
            s.oauth.insert(provider.to_string(), cred);
        })
        .unwrap();
    }
}

fn expiring(c: &OAuthCred) -> bool {
    c.expires <= oauth::now_ms() + REFRESH_SKEW_MS
}

/// Atomic replace, private to the user (mode 0600).
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    let mut f = ioti_platform::fs::private(&mut opts).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    // A file left by an earlier, failed save keeps the mode it had.
    ioti_platform::fs::set_private(&tmp)?;
    std::fs::rename(&tmp, path)
}

fn is_local(base_url: &str) -> bool {
    url::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|h| {
            h == "localhost"
                || h == "127.0.0.1"
                || h == "[::1]"
                || h == "::1"
                || h == "0.0.0.0"
                || h.ends_with(".local")
        })
}

fn from_oauth(provider: &str, cred: &OAuthCred) -> ResolvedAuth {
    match provider {
        "anthropic" => anthropic::resolved(&cred.access),
        "openai-codex" => codex::resolved(&cred.access, cred.account_id.as_deref()),
        "github-copilot" => copilot::resolved(
            &cred.access,
            cred.enterprise_url.as_deref(),
            cred.api_endpoint.as_deref(),
        ),
        _ => ResolvedAuth {
            bearer: Some(cred.access.clone()),
            ..Default::default()
        },
    }
}

/// A stored or env key; subscription tokens pasted as keys get the same shaping as OAuth logins.
fn from_key(provider: &str, key: String) -> ResolvedAuth {
    match provider {
        "anthropic" if key.contains("sk-ant-oat") => anthropic::resolved(&key),
        "openai-codex" => codex::resolved(&key, None),
        "github-copilot" => copilot::resolved(&key, None, None),
        "xai-oauth" => ResolvedAuth {
            bearer: Some(key),
            ..Default::default()
        },
        _ => ResolvedAuth {
            api_key: Some(key),
            ..Default::default()
        },
    }
}

/// Headers that depend on the request itself (merge over `ResolvedAuth::headers`):
/// Copilot initiator/vision flags and Codex session affinity.
pub fn request_headers(
    model: &Model,
    ctx: &Context,
    opts: &StreamOptions,
) -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    match model.provider.as_str() {
        "github-copilot" => {
            let initiator = match ctx.messages.last() {
                Some(Message::User { .. }) | None => "user",
                _ => "agent",
            };
            h.insert("X-Initiator".into(), initiator.into());
            h.insert(
                "X-Interaction-Type".into(),
                format!("conversation-{initiator}"),
            );
            let has_image = ctx.messages.iter().any(|m| match m {
                Message::User { content, .. } | Message::ToolResult { content, .. } => {
                    content.iter().any(|c| matches!(c, Content::Image { .. }))
                }
                Message::Assistant { .. } => false,
            });
            if has_image {
                h.insert("Copilot-Vision-Request".into(), "true".into());
            }
        }
        "openai-codex" => {
            // Only `session-id`, as codex-rs: proxies that reject underscore header names (Envoy, nginx
            // defaults) dropped `session_id`/`conversation_id` (omp 19.1.0).
            if let Some(id) = &opts.session_id {
                h.insert("session-id".into(), id.clone());
            }
        }
        _ => {}
    }
    h
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testutil;
