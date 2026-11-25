use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Value, json};

use super::oauth::{self, now_ms};
use super::testutil::{json_handler, model, serve};
use super::*;

fn query(url: &str) -> BTreeMap<String, String> {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

#[test]
fn pkce_matches_rfc7636_and_is_random() {
    assert_eq!(
        oauth::pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    let a = oauth::pkce();
    let b = oauth::pkce();
    assert_eq!(a.verifier.len(), 128);
    assert_ne!(a.verifier, b.verifier);
    assert_eq!(a.challenge, oauth::pkce_challenge(&a.verifier));
}

#[test]
fn claude_authorize_url() {
    let pkce = oauth::pkce();
    let url = anthropic::authorize_url(&pkce, "st", "http://localhost:54545/callback");
    assert!(url.starts_with("https://claude.ai/oauth/authorize?"));
    let q = query(&url);
    assert_eq!(q["client_id"], "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
    assert_eq!(q["response_type"], "code");
    assert_eq!(q["redirect_uri"], "http://localhost:54545/callback");
    assert_eq!(q["code_challenge"], pkce.challenge);
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["state"], "st");
    assert_eq!(q["code"], "true");
    assert!(q["scope"].split(' ').any(|s| s == "user:inference"));
}

#[test]
fn codex_authorize_url() {
    let pkce = oauth::pkce();
    let url = codex::authorize_url(&pkce, "st", "http://localhost:1455/auth/callback");
    assert!(url.starts_with("https://auth.openai.com/oauth/authorize?"));
    let q = query(&url);
    assert_eq!(q["client_id"], "app_EMoamEEZ73f0CkXaXp7hrann");
    assert_eq!(q["redirect_uri"], "http://localhost:1455/auth/callback");
    assert_eq!(q["code_challenge"], pkce.challenge);
    assert_eq!(q["id_token_add_organizations"], "true");
    assert_eq!(q["codex_cli_simplified_flow"], "true");
    assert!(q["scope"].contains("offline_access"));
}

#[test]
fn google_authorize_urls() {
    let cli = google::client("google-gemini-cli");
    let q = query(&google::authorize_url(
        &cli,
        None,
        "st",
        "http://127.0.0.1:8085/oauth2callback",
    ));
    assert!(q["client_id"].starts_with("681255809395-"));
    assert_eq!(q["access_type"], "offline");
    assert_eq!(q["prompt"], "consent");
    assert!(!q.contains_key("code_challenge"));

    let ag = google::client("google-antigravity");
    let pkce = oauth::pkce();
    let q = query(&google::authorize_url(
        &ag,
        Some(&pkce),
        "st",
        "http://127.0.0.1:51121/oauth-callback",
    ));
    assert!(q["client_id"].starts_with("1071006060591-"));
    assert_eq!(q["code_challenge"], pkce.challenge);
    assert!(q["scope"].contains("auth/cclog"));
    assert!(
        oauth::b64decode("R09DU1BYLTR1SGdNUG0tMW83U2stZ2VWNkN1NWNsWEZzeGw=").starts_with("GOCSPX-")
    );
}

#[test]
fn copilot_domains_and_base_urls() {
    assert_eq!(copilot::normalize_domain("").unwrap(), None);
    assert_eq!(
        copilot::normalize_domain("https://github.com/").unwrap(),
        None
    );
    assert_eq!(
        copilot::normalize_domain("Company.GHE.com")
            .unwrap()
            .as_deref(),
        Some("company.ghe.com")
    );
    assert_eq!(
        copilot::base_url(None, None),
        "https://api.githubcopilot.com"
    );
    assert_eq!(
        copilot::base_url(Some("company.ghe.com"), None),
        "https://copilot-api.company.ghe.com"
    );
    assert_eq!(
        copilot::base_url(None, Some("https://api.business.githubcopilot.com/")),
        "https://api.business.githubcopilot.com"
    );
}

#[test]
fn pasted_codes() {
    assert_eq!(
        oauth::parse_pasted("http://localhost:1/cb?code=abc&state=s1", "s1").unwrap(),
        "abc"
    );
    assert!(oauth::parse_pasted("http://localhost:1/cb?code=abc&state=bad", "s1").is_err());
    assert_eq!(oauth::parse_pasted("abc#s1", "s1").unwrap(), "abc");
    assert!(oauth::parse_pasted("abc#zzz", "s1").is_err());
    assert_eq!(oauth::parse_pasted("  abc ", "s1").unwrap(), "abc");
    assert!(oauth::parse_pasted("", "s1").is_err());
}

#[tokio::test]
async fn callback_server_returns_code() {
    let cb = oauth::Callback::bind("127.0.0.1", 0, "/cb", true)
        .await
        .unwrap();
    let uri = cb.redirect_uri.clone();
    let waiter = tokio::spawn(cb.wait("s1"));
    let client = reqwest::Client::new();
    assert_eq!(
        client.get(format!("{uri}x")).send().await.unwrap().status(),
        404
    );
    let ok = client
        .get(format!("{uri}?code=c0de&state=s1"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    assert_eq!(waiter.await.unwrap().unwrap(), "c0de");
}

#[tokio::test]
async fn resolution_order_oauth_then_stored_then_env() {
    let m = model("openai", "gpt", "https://api.openai.com/v1");
    let store = AuthStore::in_memory().with_env(&[("OPENAI_API_KEY", "env-key")]);
    assert_eq!(
        store.resolve(&m).await.unwrap().api_key.as_deref(),
        Some("env-key")
    );
    store.set_api_key("openai", "stored-key").unwrap();
    assert_eq!(
        store.resolve(&m).await.unwrap().api_key.as_deref(),
        Some("stored-key")
    );

    let xai = model("xai-oauth", "grok-4.6", "https://api.x.ai/v1");
    let store = AuthStore::in_memory().with_env(&[("XAI_API_KEY", "xai-env")]);
    assert_eq!(
        store.resolve(&xai).await.unwrap().bearer.as_deref(),
        Some("xai-env")
    );
    store.set_api_key("xai-oauth", "xai-stored").unwrap();
    assert_eq!(
        store.resolve(&xai).await.unwrap().bearer.as_deref(),
        Some("xai-stored")
    );
    let cred = OAuthCred {
        access: "oauth-tok".into(),
        refresh: "r".into(),
        expires: now_ms() + 3_600_000,
        ..Default::default()
    };
    store.insert_oauth("xai-oauth", cred);
    assert_eq!(
        store.resolve(&xai).await.unwrap().bearer.as_deref(),
        Some("oauth-tok")
    );

    let statuses = store.status();
    let sources: Vec<_> = statuses
        .iter()
        .filter(|s| s.provider == "xai-oauth")
        .map(|s| s.source)
        .collect();
    assert_eq!(
        sources,
        [
            CredentialSource::Oauth,
            CredentialSource::ApiKey,
            CredentialSource::Env
        ]
    );
    store.remove("xai-oauth").unwrap();
    assert_eq!(
        store.resolve(&xai).await.unwrap().bearer.as_deref(),
        Some("xai-env")
    );
}

#[tokio::test]
async fn anthropic_env_oauth_token_wins_and_gets_claude_code_shaping() {
    let m = model("anthropic", "claude-opus-5-5", "https://api.anthropic.com");
    let store = AuthStore::in_memory().with_env(&[
        ("ANTHROPIC_API_KEY", "sk-ant-api"),
        ("ANTHROPIC_OAUTH_TOKEN", "sk-ant-oat01-x"),
    ]);
    let a = store.resolve(&m).await.unwrap();
    assert_eq!(a.bearer.as_deref(), Some("sk-ant-oat01-x"));
    assert_eq!(a.api_key, None);
    assert!(a.headers["anthropic-beta"].contains("oauth-2025-04-20"));
    assert!(a.headers["User-Agent"].starts_with("claude-cli/"));
    assert_eq!(
        a.system_prefix.as_deref(),
        Some("You are Claude Code, Anthropic's official CLI for Claude.")
    );
    assert_eq!(a.tool_prefix.as_deref(), Some("_"));

    let store = AuthStore::in_memory().with_env(&[("ANTHROPIC_API_KEY", "sk-ant-api")]);
    let a = store.resolve(&m).await.unwrap();
    assert_eq!(a.api_key.as_deref(), Some("sk-ant-api"));
    assert!(a.system_prefix.is_none());
}

#[tokio::test]
async fn missing_credentials_name_provider_and_fix() {
    let store = AuthStore::in_memory().with_env(&[]);
    let err = store
        .resolve(&model("anthropic", "claude", "https://api.anthropic.com"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("anthropic")
            && err.contains("Claude Pro/Max")
            && err.contains("ANTHROPIC_API_KEY"),
        "{err}"
    );
    let local = store
        .resolve(&model("lm-studio", "qwen", "http://localhost:1234/v1"))
        .await
        .unwrap();
    assert!(local.api_key.is_none() && local.bearer.is_none());
}

#[tokio::test]
async fn codex_and_copilot_shaping() {
    let claims = json!({ "https://api.openai.com/auth": { "chatgpt_account_id": "acct-1" } });
    let jwt = format!(
        "h.{}.s",
        base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            claims.to_string()
        )
    );
    let store = AuthStore::in_memory().with_env(&[
        ("OPENAI_CODEX_OAUTH_TOKEN", jwt.as_str()),
        ("COPILOT_GITHUB_TOKEN", "gho_x"),
    ]);
    let a = store
        .resolve(&model(
            "openai-codex",
            "gpt-5.5",
            "https://chatgpt.com/backend-api",
        ))
        .await
        .unwrap();
    assert_eq!(a.bearer.as_deref(), Some(jwt.as_str()));
    assert_eq!(a.headers["chatgpt-account-id"], "acct-1");
    assert_eq!(
        a.base_url.as_deref(),
        Some("https://chatgpt.com/backend-api/codex")
    );

    let m = model("github-copilot", "gpt-5.5", "https://api.githubcopilot.com");
    let a = store.resolve(&m).await.unwrap();
    assert_eq!(a.bearer.as_deref(), Some("gho_x"));
    assert_eq!(a.headers["Copilot-Integration-Id"], "copilot-chat");
    assert_eq!(a.base_url.as_deref(), Some("https://api.githubcopilot.com"));

    let mut ctx = Context::default();
    ctx.messages.push(Message::User {
        content: vec![Content::Text { text: "hi".into() }],
        timestamp: 0,
    });
    let h = request_headers(&m, &ctx, &StreamOptions::default());
    assert_eq!(h["X-Initiator"], "user");
    ctx.messages.push(Message::ToolResult {
        tool_call_id: "1".into(),
        tool_name: "t".into(),
        content: vec![Content::Image {
            mime_type: "image/png".into(),
            data: "AA==".into(),
        }],
        is_error: false,
        timestamp: 0,
    });
    let h = request_headers(&m, &ctx, &StreamOptions::default());
    assert_eq!(h["X-Initiator"], "agent");
    assert_eq!(h["Copilot-Vision-Request"], "true");
}

fn expired(refresh: &str) -> OAuthCred {
    OAuthCred {
        access: "old".into(),
        refresh: refresh.into(),
        expires: now_ms() + 10_000, // inside the 60 s refresh window
        email: Some("me@example.com".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn claude_refresh_is_single_flight_and_persisted() {
    let (base, log) = serve(json_handler(|r| {
        assert_eq!(r.path, "/v1/oauth/token");
        (
            200,
            json!({ "access_token": "new", "refresh_token": "r2", "expires_in": 28800 })
                .to_string(),
        )
    }))
    .await;
    let dir = std::env::temp_dir().join(format!("harness-auth-{}", oauth::random_state()));
    let path = dir.join("credentials.json");
    let secrets = Arc::new(secrets::MemSecrets::default());
    let mut store = AuthStore::open_with(&path, Some(secrets.clone()))
        .unwrap()
        .with_env(&[]);
    store.net.redirect("https://api.anthropic.com", &base);
    store.insert_oauth("anthropic", expired("r1"));
    let store = Arc::new(store);
    let m = model("anthropic", "claude-opus-5-5", "https://api.anthropic.com");

    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let (s, m) = (store.clone(), m.clone());
            tokio::spawn(async move { s.resolve(&m).await.unwrap() })
        })
        .collect();
    for t in tasks {
        assert_eq!(t.await.unwrap().bearer.as_deref(), Some("new"));
    }
    let reqs = log.lock().unwrap();
    assert_eq!(reqs.len(), 1, "refresh must be single-flight");
    let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert_eq!(body["grant_type"], "refresh_token");
    assert_eq!(body["refresh_token"], "r1");
    assert!(reqs[0].headers.contains("anthropic-beta: oauth-2025-04-20"));
    drop(reqs);

    let reopened = AuthStore::open_with(&path, Some(secrets.clone())).unwrap();
    let cred = reopened.oauth_cred("anthropic").unwrap();
    assert_eq!((cred.access.as_str(), cred.refresh.as_str()), ("new", "r2"));
    assert_eq!(cred.email.as_deref(), Some("me@example.com"));
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(!file.contains("\"new\"") && !file.contains("r2"), "{file}");
    // expires_in minus the 5 min skew
    assert!((cred.expires - (now_ms() + 28_800_000 - 300_000)).abs() < 5_000);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn fresh_token_is_not_refreshed() {
    let (base, log) = serve(json_handler(|_| (500, "{}".into()))).await;
    let mut store = AuthStore::in_memory().with_env(&[]);
    store.net.redirect("https://api.anthropic.com", &base);
    store.insert_oauth(
        "anthropic",
        OAuthCred {
            expires: now_ms() + 3_600_000,
            ..expired("r1")
        },
    );
    let a = store
        .resolve(&model("anthropic", "c", "https://api.anthropic.com"))
        .await
        .unwrap();
    assert_eq!(a.bearer.as_deref(), Some("old"));
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn refresh_failure_names_provider_and_fix() {
    let (base, _log) = serve(json_handler(|_| {
        (400, json!({ "error": "invalid_grant" }).to_string())
    }))
    .await;
    let mut store = AuthStore::in_memory().with_env(&[]);
    store.net.redirect("https://auth.openai.com", &base);
    store.insert_oauth("openai-codex", expired("r1"));
    let err = store
        .resolve(&model(
            "openai-codex",
            "gpt-5.5",
            "https://chatgpt.com/backend-api",
        ))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("ChatGPT") && msg.contains("invalid_grant") && msg.contains("Log in"),
        "{msg}"
    );
}

#[tokio::test]
async fn google_refresh_keeps_refresh_token_and_project() {
    let (base, log) = serve(json_handler(|_| {
        (
            200,
            json!({ "access_token": "g2", "expires_in": 3599 }).to_string(),
        )
    }))
    .await;
    let mut store = AuthStore::in_memory().with_env(&[]);
    store.net.redirect("https://oauth2.googleapis.com", &base);
    store.insert_oauth(
        "google-gemini-cli",
        OAuthCred {
            project_id: Some("proj-1".into()),
            ..expired("g-refresh")
        },
    );
    let a = store
        .resolve(&model(
            "google-gemini-cli",
            "gemini-2.5-pro",
            "https://cloudcode-pa.googleapis.com",
        ))
        .await
        .unwrap();
    assert_eq!(a.bearer.as_deref(), Some("g2"));
    assert_eq!(a.project_id.as_deref(), Some("proj-1"));
    assert!(a.headers["User-Agent"].starts_with("GeminiCLI/"));
    let cred = store.oauth_cred("google-gemini-cli").unwrap();
    assert_eq!(cred.refresh, "g-refresh");
    let body = &log.lock().unwrap()[0].body;
    assert!(
        body.contains("grant_type=refresh_token") && body.contains("client_secret=GOCSPX-"),
        "{body}"
    );
}

#[tokio::test]
async fn secrets_live_in_keychain_not_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credentials.json");
    let secrets = Arc::new(secrets::MemSecrets::default());
    let store = AuthStore::open_with(&path, Some(secrets.clone()))
        .unwrap()
        .with_env(&[]);
    store.set_api_key("openai", "sk-secret").unwrap();
    let cred = OAuthCred {
        access: "acc-secret".into(),
        refresh: "ref-secret".into(),
        expires: now_ms() + 3_600_000,
        email: Some("me@example.com".into()),
        ..Default::default()
    };
    store.insert_oauth("anthropic", cred.clone());

    let file = std::fs::read_to_string(&path).unwrap();
    assert!(!file.contains("secret"), "{file}");
    assert!(
        file.contains("me@example.com") && file.contains("openai"),
        "{file}"
    );
    let kc = secrets.0.lock().unwrap().clone();
    assert_eq!(
        kc.keys().collect::<Vec<_>>(),
        ["credentials"],
        "one Keychain item"
    );
    let blob: Value = serde_json::from_str(&kc["credentials"]).unwrap();
    assert_eq!(blob["api_keys"]["openai"], "sk-secret");
    assert_eq!(blob["oauth"]["anthropic"]["access"], "acc-secret");
    assert_eq!(blob["oauth"]["anthropic"]["refresh"], "ref-secret");

    let reopened = AuthStore::open_with(&path, Some(secrets.clone()))
        .unwrap()
        .with_env(&[]);
    assert_eq!(reopened.oauth_cred("anthropic"), Some(cred));
    let a = reopened
        .resolve(&model("openai", "gpt", "https://api.openai.com/v1"))
        .await
        .unwrap();
    assert_eq!(a.api_key.as_deref(), Some("sk-secret"));

    reopened.remove("openai").unwrap();
    reopened.remove("anthropic").unwrap();
    assert!(secrets.0.lock().unwrap().is_empty());
}

#[test]
fn open_migrates_file_secrets_into_keychain() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credentials.json");
    let legacy = json!({
        "api_keys": { "openai": "sk-legacy" },
        "oauth": { "anthropic": { "access": "acc-legacy", "refresh": "ref-legacy", "expires": 1, "email": "me@example.com" } },
    });
    std::fs::write(&path, legacy.to_string()).unwrap();
    let secrets = Arc::new(secrets::MemSecrets::default());
    let store = AuthStore::open_with(&path, Some(secrets.clone())).unwrap();

    let file = std::fs::read_to_string(&path).unwrap();
    assert!(!file.contains("legacy"), "{file}");
    assert!(file.contains("me@example.com"), "{file}");
    let blob: Value = serde_json::from_str(&secrets.0.lock().unwrap()["credentials"]).unwrap();
    assert_eq!(blob["api_keys"]["openai"], "sk-legacy");
    let cred = store.oauth_cred("anthropic").unwrap();
    assert_eq!(
        (cred.access.as_str(), cred.refresh.as_str(), cred.expires),
        ("acc-legacy", "ref-legacy", 1)
    );

    // Entries missing from the Keychain item are dropped.
    secrets.0.lock().unwrap().insert(
        "credentials".into(),
        json!({ "oauth": blob["oauth"] }).to_string(),
    );
    let reopened = AuthStore::open_with(&path, Some(secrets.clone())).unwrap();
    assert!(
        reopened
            .status()
            .iter()
            .all(|s| s.source != CredentialSource::ApiKey || s.provider != "openai")
    );
    assert!(reopened.oauth_cred("anthropic").is_some());
    assert!(!std::fs::read_to_string(&path).unwrap().contains("openai"));
}

#[test]
fn open_merges_per_provider_items_into_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credentials.json");
    let file = json!({
        "api_keys": { "openai": "" },
        "oauth": { "anthropic": { "expires": 1, "email": "me@example.com" } },
    });
    std::fs::write(&path, file.to_string()).unwrap();
    let secrets = Arc::new(secrets::MemSecrets::default());
    {
        let mut kc = secrets.0.lock().unwrap();
        kc.insert("openai:api_key".into(), "sk-old".into());
        kc.insert(
            "anthropic:oauth".into(),
            json!({ "access": "a", "refresh": "r" }).to_string(),
        );
    }
    let store = AuthStore::open_with(&path, Some(secrets.clone())).unwrap();

    let kc = secrets.0.lock().unwrap().clone();
    assert_eq!(
        kc.keys().collect::<Vec<_>>(),
        ["credentials"],
        "old items deleted"
    );
    let blob: Value = serde_json::from_str(&kc["credentials"]).unwrap();
    assert_eq!(blob["api_keys"]["openai"], "sk-old");
    assert_eq!(
        blob["oauth"]["anthropic"],
        json!({ "access": "a", "refresh": "r" })
    );
    let cred = store.oauth_cred("anthropic").unwrap();
    assert_eq!((cred.access.as_str(), cred.refresh.as_str()), ("a", "r"));
    assert!(
        store
            .status()
            .iter()
            .any(|s| s.source == CredentialSource::ApiKey && s.provider == "openai")
    );
}

#[test]
fn file_backend_keeps_secrets_in_file_and_drops_stripped_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credentials.json");
    std::fs::write(&path, json!({ "api_keys": { "openai": "" } }).to_string()).unwrap();
    let store = AuthStore::open_with(&path, None).unwrap();
    assert!(
        store
            .status()
            .iter()
            .all(|s| s.source != CredentialSource::ApiKey)
    );
    store.set_api_key("xai", "xai-key").unwrap();
    let file = std::fs::read_to_string(&path).unwrap();
    assert!(file.contains("xai-key"), "{file}");
}

#[test]
fn keychain_is_release_only_unless_forced() {
    use secrets::use_keychain;
    assert!(use_keychain(None, false));
    assert!(!use_keychain(None, true));
    assert!(use_keychain(Some("1"), true));
    assert!(!use_keychain(Some("0"), false));
}

struct NoUi;

impl LoginUi for NoUi {
    fn open_url(&self, _: &str) {}
    fn show_device_code(&self, _: &str, _: &str) {}
    fn prompt<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async { Err(anyhow!("cancelled")) })
    }
}

#[tokio::test]
async fn login_future_is_send_and_unknown_provider_errors() {
    fn is_send<T: Send>(t: T) -> T {
        t
    }
    let store = AuthStore::in_memory();
    let err = is_send(store.login("openai", &NoUi)).await.unwrap_err();
    assert!(err.to_string().contains("API key"));
}

#[test]
fn has_credentials_covers_every_source() {
    let store = AuthStore::in_memory().with_env(&[("XAI_API_KEY", "xai-env")]);
    let openai = model("openai", "gpt", "https://api.openai.com/v1");
    let anthropic = model("anthropic", "c", "https://api.anthropic.com");
    assert!(!store.has_credentials(&openai));
    assert!(!store.has_credentials(&anthropic));
    // env var
    assert!(store.has_credentials(&model("xai", "grok", "https://api.x.ai/v1")));
    // local endpoint needs no key
    assert!(store.has_credentials(&model("ollama", "llama", "http://localhost:11434/v1")));
    // stored API key
    store.set_api_key("openai", "sk").unwrap();
    assert!(store.has_credentials(&openai));
    // OAuth login
    store.insert_oauth("anthropic", expired("r1"));
    assert!(store.has_credentials(&anthropic));
}

#[test]
fn renamed_service_moves_items_and_deletes_old_only_after_write() {
    use secrets::{MemSecrets, ReadOnly, Renamed, Secrets};
    let (new, old) = (
        Arc::new(MemSecrets::default()),
        Arc::new(MemSecrets::default()),
    );
    old.set("credentials", "blob").unwrap();
    let s = Renamed {
        new: new.clone(),
        old: old.clone(),
    };
    assert_eq!(s.get("credentials").unwrap().as_deref(), Some("blob"));
    assert_eq!(new.get("credentials").unwrap().as_deref(), Some("blob"));
    assert_eq!(old.get("credentials").unwrap(), None);
    assert_eq!(s.get("missing").unwrap(), None);

    // The new item wins; delete clears both so nothing comes back.
    old.set("credentials", "stale").unwrap();
    assert_eq!(s.get("credentials").unwrap().as_deref(), Some("blob"));
    s.delete("credentials").unwrap();
    assert_eq!(s.get("credentials").unwrap(), None);
    assert_eq!(old.get("credentials").unwrap(), None);

    // A failed write keeps the old item.
    old.set("credentials", "blob").unwrap();
    let s = Renamed {
        new: ReadOnly,
        old: old.clone(),
    };
    assert_eq!(s.get("credentials").unwrap().as_deref(), Some("blob"));
    assert_eq!(old.get("credentials").unwrap().as_deref(), Some("blob"));
}

#[test]
fn open_reads_credentials_from_the_old_keychain_service() {
    use secrets::{MemSecrets, Renamed, Secrets};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("credentials.json");
    let file = json!({ "api_keys": { "openai": "" } });
    std::fs::write(&path, file.to_string()).unwrap();
    let (new, old) = (
        Arc::new(MemSecrets::default()),
        Arc::new(MemSecrets::default()),
    );
    old.set(
        "credentials",
        &json!({ "api_keys": { "openai": "sk-old" } }).to_string(),
    )
    .unwrap();
    let s: Arc<dyn Secrets> = Arc::new(Renamed {
        new: new.clone(),
        old: old.clone(),
    });
    let store = AuthStore::open_with(&path, Some(s)).unwrap();
    assert!(
        store
            .status()
            .iter()
            .any(|s| s.source == CredentialSource::ApiKey && s.provider == "openai")
    );
    assert!(new.get("credentials").unwrap().unwrap().contains("sk-old"));
    assert!(old.0.lock().unwrap().is_empty());
}

#[test]
fn env_var_falls_back_to_the_old_prefix() {
    // Unique names: tests run in parallel in one process.
    unsafe { std::env::set_var("HERNESS_TEST_FALLBACK_ONLY", "old") };
    assert_eq!(
        crate::env_var("HARNESS_TEST_FALLBACK_ONLY").as_deref(),
        Some("old")
    );
    unsafe {
        std::env::set_var("HERNESS_TEST_FALLBACK_BOTH", "old");
        std::env::set_var("HARNESS_TEST_FALLBACK_BOTH", "new");
    }
    assert_eq!(
        crate::env_var("HARNESS_TEST_FALLBACK_BOTH").as_deref(),
        Some("new")
    );
    assert_eq!(crate::env_var("HARNESS_TEST_FALLBACK_NONE"), None);
}
