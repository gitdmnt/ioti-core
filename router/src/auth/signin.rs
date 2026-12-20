//! Sign-in to OAuth-protected HTTP resources (MCP servers) without provider-specific code. The authorization
//! server comes from the resource's metadata (RFC 9728, then RFC 8414 or OpenID discovery); the login is the
//! authorization-code flow with PKCE and a loopback redirect; the refresh uses the token URL stored with the tokens.
//!
//! Each sign-in is kept as the item `<account>:oauth`, its client secret as `<account>:client_secret`, where
//! the other secrets of the build go (`Signins`).

use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::oauth::{self, Callback, Net};
use super::{AuthStore, LoginUi, REFRESH_SKEW_MS, Secrets};

/// Where the items of the sign-ins live.
pub(crate) enum Signins {
    /// The credential store of the system (release builds).
    Store(Arc<dyn Secrets>),
    /// The credentials file (`Stored::signins`), as the other secrets of a build without the store. Builds
    /// before this one kept the items in `earlier` in every build: an item the file has no entry for is read
    /// from there once and moved in (`earlier` keeps its copy). `moving` keeps two reads of one item from
    /// both asking the store.
    File {
        earlier: Option<Arc<dyn Secrets>>,
        moving: Mutex<()>,
    },
}

impl Signins {
    /// `keychain` when the other secrets go to the credential store (`wanted`), else the file with `keychain`
    /// as the earlier store; `None` when the store is wanted but the system has none.
    pub(crate) fn new(wanted: bool, keychain: Option<Arc<dyn Secrets>>) -> Option<Self> {
        if wanted {
            return keychain.map(Self::Store);
        }
        Some(Self::File {
            earlier: keychain,
            moving: Mutex::default(),
        })
    }
}

/// What `AuthStore::sign_in` signs in to.
pub struct SignInRequest<'a> {
    /// The protected resource (the MCP server URL); its metadata names the authorization server.
    pub resource: &'a str,
    pub client_id: &'a str,
    pub scopes: &'a [String],
}

/// One sign-in, without secrets.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SignInStatus {
    /// From the ID token, when the authorization server speaks OpenID Connect.
    pub email: Option<String>,
    /// Access-token expiry, unix ms (refreshed automatically).
    pub expires_at: i64,
}

/// The stored `<account>:oauth` item: tokens plus what the refresh needs.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct SignedIn {
    access: String,
    refresh: String,
    /// unix ms
    expires: i64,
    token_url: String,
    client_id: String,
    resource: String,
    #[serde(default)]
    email: Option<String>,
}

impl SignedIn {
    fn status(&self) -> SignInStatus {
        SignInStatus {
            email: self.email.clone(),
            expires_at: self.expires,
        }
    }
}

/// `/.well-known/<name>` of `base`'s origin, inserted before `base`'s path (RFC 8414 section 3.1).
fn inserted(base: &url::Url, name: &str) -> String {
    let origin = base.origin().ascii_serialization();
    format!(
        "{origin}/.well-known/{name}{}",
        base.path().trim_end_matches('/')
    )
}

/// Protected-resource metadata locations (RFC 9728 section 3.1): path-inserted, then the origin's.
fn resource_metadata_urls(resource: &str) -> Result<Vec<String>> {
    let u = url::Url::parse(resource).context("invalid resource URL")?;
    let mut urls = vec![inserted(&u, "oauth-protected-resource")];
    let root = format!(
        "{}/.well-known/oauth-protected-resource",
        u.origin().ascii_serialization()
    );
    if urls[0] != root {
        urls.push(root);
    }
    Ok(urls)
}

/// Authorization-server metadata locations, in the order of the MCP authorization spec: RFC 8414, OpenID
/// Connect path-inserted, OpenID Connect path-appended (the last only for issuers with a path).
fn server_metadata_urls(issuer: &str) -> Result<Vec<String>> {
    let u = url::Url::parse(issuer).context("invalid authorization server URL")?;
    let mut urls = vec![
        inserted(&u, "oauth-authorization-server"),
        inserted(&u, "openid-configuration"),
    ];
    let path = u.path().trim_end_matches('/');
    if !path.is_empty() {
        urls.push(format!(
            "{}{path}/.well-known/openid-configuration",
            u.origin().ascii_serialization()
        ));
    }
    Ok(urls)
}

async fn first_json(net: &Net, urls: &[String]) -> Result<Value> {
    let mut last = anyhow!("no metadata URL");
    for url in urls {
        match net.get_json(url, &[]).await {
            Ok(v) if v.is_object() => return Ok(v),
            Ok(_) => last = anyhow!("{url} is not a JSON object"),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn strings<'a>(v: &'a Value, pointer: &str) -> Vec<&'a str> {
    v.pointer(pointer)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// `base` with `params` added to its query.
fn with_query(base: &str, params: &[(&str, &str)]) -> Result<String> {
    let mut u = url::Url::parse(base).context("invalid authorization endpoint")?;
    u.query_pairs_mut().extend_pairs(params);
    Ok(u.into())
}

fn token_form<'a>(
    mut form: Vec<(&'a str, &'a str)>,
    client_id: &'a str,
    secret: Option<&'a str>,
    resource: &'a str,
) -> Vec<(&'a str, &'a str)> {
    form.push(("client_id", client_id));
    if let Some(secret) = secret {
        form.push(("client_secret", secret));
    }
    // RFC 8707: the MCP authorization spec binds tokens to the server they are for.
    form.push(("resource", resource));
    form
}

fn oauth_item(account: &str) -> String {
    format!("{account}:oauth")
}

fn secret_item(account: &str) -> String {
    format!("{account}:client_secret")
}

impl AuthStore {
    fn signin_store(&self) -> Result<&Signins> {
        self.signins
            .as_ref()
            .ok_or_else(|| anyhow!("signing in to a server needs the credential store of the system (Keychain, Credential Manager, Secret Service)"))
    }

    /// The item `name` of the sign-ins; `None` when there is none.
    fn signin_item(&self, name: &str) -> Result<Option<String>> {
        match self.signin_store()? {
            Signins::Store(store) => store.get(name),
            Signins::File { earlier, moving } => {
                let _moving = moving.lock().unwrap();
                if let Some(value) = self.stored.lock().unwrap().signins.get(name) {
                    return Ok(value.clone());
                }
                let Some(earlier) = earlier else {
                    return Ok(None);
                };
                let value = earlier.get(name)?;
                self.update(|s| {
                    s.signins.insert(name.to_string(), value.clone());
                })?;
                Ok(value)
            }
        }
    }

    /// Saves (`Some`) or deletes (`None`) the item `name` of the sign-ins.
    fn set_signin_item(&self, name: &str, value: Option<&str>) -> Result<()> {
        match self.signin_store()? {
            Signins::Store(store) => match value {
                Some(v) => store.set(name, v),
                None => store.delete(name),
            },
            Signins::File { moving, .. } => {
                let _moving = moving.lock().unwrap();
                self.update(|s| {
                    s.signins
                        .insert(name.to_string(), value.map(str::to_string));
                })
            }
        }
    }

    /// Saves (`Some`, non-empty) or deletes the client secret `sign_in` and the refresh send for `account`.
    pub fn set_client_secret(&self, account: &str, secret: Option<&str>) -> Result<()> {
        let secret = secret.map(str::trim).filter(|s| !s.is_empty());
        self.set_signin_item(&secret_item(account), secret)
    }

    fn signed_in(&self, account: &str) -> Result<Option<SignedIn>> {
        if let Some(c) = self.signed.lock().unwrap().get(account) {
            return Ok(c.clone());
        }
        if self.signins.is_none() {
            return Ok(None);
        }
        let cred = match self.signin_item(&oauth_item(account))? {
            Some(json) => Some(
                serde_json::from_str::<SignedIn>(&json)
                    .with_context(|| format!("sign-in item {} is corrupt", oauth_item(account)))?,
            ),
            None => None,
        };
        self.signed
            .lock()
            .unwrap()
            .insert(account.to_string(), cred.clone());
        Ok(cred)
    }

    fn save_signed_in(&self, account: &str, cred: SignedIn) -> Result<()> {
        self.set_signin_item(&oauth_item(account), Some(&serde_json::to_string(&cred)?))?;
        self.signed
            .lock()
            .unwrap()
            .insert(account.to_string(), Some(cred));
        Ok(())
    }

    /// Interactive sign-in to `req.resource` under `account` (e.g. `mcp:<server>`); replaces any earlier one.
    /// Always asks for consent and offline access, so the server returns a refresh token.
    pub async fn sign_in(
        &self,
        account: &str,
        req: &SignInRequest<'_>,
        ui: &dyn LoginUi,
    ) -> Result<SignInStatus> {
        let secret = self.signin_item(&secret_item(account))?;
        let net = &self.net;
        let resource_meta = first_json(net, &resource_metadata_urls(req.resource)?)
            .await
            .context("the server publishes no OAuth protected-resource metadata")?;
        let issuer = oauth::str_at(&resource_meta, "/authorization_servers/0")
            .context("the server's metadata names no authorization server")?;
        let meta = first_json(net, &server_metadata_urls(issuer)?)
            .await
            .with_context(|| format!("reading the metadata of {issuer}"))?;
        let authorize = oauth::str_at(&meta, "/authorization_endpoint")
            .context("the authorization server has no authorization_endpoint")?;
        let token_url = oauth::str_at(&meta, "/token_endpoint")
            .context("the authorization server has no token_endpoint")?
            .to_string();
        let supported = strings(&meta, "/scopes_supported");
        let mut scopes: Vec<&str> = req.scopes.iter().map(String::as_str).collect();
        // `openid email` puts the account's address in the ID token; `offline_access` is the OpenID way to a refresh token.
        for extra in ["openid", "email", "offline_access"] {
            if supported.contains(&extra) && !scopes.contains(&extra) {
                scopes.push(extra);
            }
        }
        let scope = scopes.join(" ");
        let pkce = oauth::pkce();
        let state = oauth::random_state();
        let callback = Callback::bind("127.0.0.1", 0, "/oauth-callback", true).await?;
        let redirect_uri = callback.redirect_uri.clone();
        let mut params = vec![
            ("client_id", req.client_id),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri.as_str()),
            ("state", state.as_str()),
            ("code_challenge", pkce.challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("resource", req.resource),
            // Google's switch to a refresh token; other servers ignore unknown parameters (RFC 6749 3.1).
            ("access_type", "offline"),
            ("prompt", "consent"),
        ];
        if !scope.is_empty() {
            params.push(("scope", scope.as_str()));
        }
        let url = with_query(authorize, &params)?;
        let code = oauth::browser_code(ui, &url, callback, &state).await?;
        let form = token_form(
            vec![
                ("grant_type", "authorization_code"),
                ("code", code.as_str()),
                ("redirect_uri", redirect_uri.as_str()),
                ("code_verifier", pkce.verifier.as_str()),
            ],
            req.client_id,
            secret.as_deref(),
            req.resource,
        );
        let resp = net.post_form(&token_url, &[], &form).await?;
        let access =
            oauth::str_at(&resp, "/access_token").context("token response has no access_token")?;
        let refresh = oauth::str_at(&resp, "/refresh_token")
            .context("the authorization server returned no refresh token; sign in again")?;
        let email = oauth::str_at(&resp, "/id_token")
            .and_then(oauth::jwt_claims)
            .and_then(|c| oauth::str_at(&c, "/email").map(str::to_owned));
        let cred = SignedIn {
            access: access.to_string(),
            refresh: refresh.to_string(),
            expires: oauth::expires_from(&resp, access, 0),
            token_url,
            client_id: req.client_id.to_string(),
            resource: req.resource.to_string(),
            email,
        };
        let status = cred.status();
        self.save_signed_in(account, cred)?;
        Ok(status)
    }

    /// The sign-in of `account`, or `None` when it has none.
    pub fn sign_in_status(&self, account: &str) -> Result<Option<SignInStatus>> {
        Ok(self.signed_in(account)?.as_ref().map(SignedIn::status))
    }

    /// Forgets the tokens of `account`; its client secret stays (it belongs to the server's settings).
    pub fn sign_out(&self, account: &str) -> Result<()> {
        if self.signins.is_some() {
            self.set_signin_item(&oauth_item(account), None)?;
        }
        self.signed
            .lock()
            .unwrap()
            .insert(account.to_string(), None);
        Ok(())
    }

    /// The access token of `account`, refreshed (single-flight) when it expires within 60 s. `None` when not signed in.
    pub async fn signed_in_token(&self, account: &str) -> Result<Option<String>> {
        let fresh = |c: &SignedIn| c.expires > oauth::now_ms() + REFRESH_SKEW_MS;
        match self.signed_in(account)? {
            None => return Ok(None),
            Some(c) if fresh(&c) => return Ok(Some(c.access)),
            Some(_) => {}
        }
        let lock = self
            .refresh_locks
            .lock()
            .unwrap()
            .entry(account.to_string())
            .or_default()
            .clone();
        let _guard = lock.lock().await;
        // Another caller may have refreshed (or signed out) while we waited.
        let cred = match self.signed_in(account)? {
            None => return Ok(None),
            Some(c) if fresh(&c) => return Ok(Some(c.access)),
            Some(c) => c,
        };
        let secret = self.signin_item(&secret_item(account))?;
        let form = token_form(
            vec![
                ("grant_type", "refresh_token"),
                ("refresh_token", cred.refresh.as_str()),
            ],
            &cred.client_id,
            secret.as_deref(),
            &cred.resource,
        );
        let resp = self
            .net
            .post_form(&cred.token_url, &[], &form)
            .await
            .map_err(|e| {
                anyhow!("{account}: token refresh failed: {e:#}. Sign in again in Settings.")
            })?;
        let access = oauth::str_at(&resp, "/access_token").ok_or_else(|| {
            anyhow!("{account}: token refresh returned no access_token. Sign in again in Settings.")
        })?;
        let refreshed = SignedIn {
            access: access.to_string(),
            // Servers may keep the refresh token unchanged and omit it.
            refresh: oauth::str_at(&resp, "/refresh_token")
                .unwrap_or(&cred.refresh)
                .to_string(),
            expires: oauth::expires_from(&resp, access, 0),
            ..cred
        };
        self.save_signed_in(account, refreshed)?;
        Ok(Some(access.to_string()))
    }
}

#[cfg(test)]
mod tests;
