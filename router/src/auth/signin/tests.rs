use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use base64::Engine as _;
use futures::future::BoxFuture;
use serde_json::json;

use super::super::secrets::MemSecrets;
use super::super::testutil::{json_handler, serve};
use super::*;

#[test]
fn metadata_locations_follow_rfc_9728_and_8414() {
    assert_eq!(
        resource_metadata_urls("https://mcp.example.com/mcp/v1self").unwrap(),
        [
            "https://mcp.example.com/.well-known/oauth-protected-resource/mcp/v1self",
            "https://mcp.example.com/.well-known/oauth-protected-resource",
        ]
    );
    assert_eq!(
        resource_metadata_urls("https://mcp.example.com/").unwrap(),
        ["https://mcp.example.com/.well-known/oauth-protected-resource"]
    );
    assert_eq!(
        server_metadata_urls("https://accounts.example.com/").unwrap(),
        [
            "https://accounts.example.com/.well-known/oauth-authorization-server",
            "https://accounts.example.com/.well-known/openid-configuration",
        ]
    );
    assert_eq!(
        server_metadata_urls("https://auth.example.com/tenant").unwrap(),
        [
            "https://auth.example.com/.well-known/oauth-authorization-server/tenant",
            "https://auth.example.com/.well-known/openid-configuration/tenant",
            "https://auth.example.com/tenant/.well-known/openid-configuration",
        ]
    );
}

/// Plays the browser: checks the authorization URL, then follows the redirect with `code`.
struct Browser(Mutex<Option<String>>);

impl LoginUi for Browser {
    fn open_url(&self, url: &str) {
        *self.0.lock().unwrap() = Some(url.to_string());
        let u = url::Url::parse(url).unwrap();
        let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
        let target = format!("{}?code=the-code&state={}", q["redirect_uri"], q["state"]);
        tokio::spawn(async move { reqwest::get(target).await.unwrap() });
    }
    fn show_device_code(&self, _: &str, _: &str) {}
    fn prompt<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(std::future::pending())
    }
}

fn id_token(claims: serde_json::Value) -> String {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!("e30.{}.sig", b64.encode(claims.to_string()))
}

#[tokio::test]
async fn sign_in_discovers_the_server_and_refreshes_from_the_keychain() {
    let base: Arc<OnceLock<String>> = Arc::default();
    let b = base.clone();
    let (url, log) = serve(json_handler(move |r| {
        let base = b.get().unwrap();
        let form: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(r.body.as_bytes())
                .into_owned()
                .collect();
        match (r.method.as_str(), r.path.as_str()) {
            ("GET", "/.well-known/oauth-protected-resource/mcp") => (
                200,
                json!({"resource": format!("{base}/mcp"), "authorization_servers": [format!("{base}/as")]})
                    .to_string(),
            ),
            ("GET", "/.well-known/openid-configuration/as") => (
                200,
                json!({
                    "authorization_endpoint": format!("{base}/as/authorize?tenant=1"),
                    "token_endpoint": format!("{base}/as/token"),
                    "scopes_supported": ["openid", "email", "profile"],
                })
                .to_string(),
            ),
            ("POST", "/as/token") if form["grant_type"] == "authorization_code" => {
                assert_eq!(form["code"], "the-code");
                assert_eq!(form["client_secret"], "shh");
                assert_eq!(form["resource"], format!("{base}/mcp"));
                assert_eq!(
                    super::super::oauth::pkce_challenge(&form["code_verifier"]).len(),
                    43
                );
                (
                    200,
                    json!({
                        "access_token": "access-1",
                        "refresh_token": "refresh-1",
                        "expires_in": 0,
                        "id_token": id_token(json!({"email": "me@example.com"})),
                    })
                    .to_string(),
                )
            }
            ("POST", "/as/token") => {
                assert_eq!(form["grant_type"], "refresh_token");
                assert_eq!(form["refresh_token"], "refresh-1");
                assert_eq!(form["client_id"], "client-1");
                assert_eq!(form["client_secret"], "shh");
                (
                    200,
                    json!({"access_token": "access-2", "expires_in": 3600}).to_string(),
                )
            }
            _ => (404, "{}".into()),
        }
    }))
    .await;
    base.set(url.clone()).unwrap();

    let mut store = AuthStore::in_memory();
    let keychain = Arc::new(MemSecrets::default());
    store.signins = Some(keychain.clone());
    store.set_client_secret("mcp:x", Some("shh")).unwrap();
    assert_eq!(store.signed_in_token("mcp:x").await.unwrap(), None);

    let browser = Browser(Mutex::default());
    let resource = format!("{url}/mcp");
    let status = store
        .sign_in(
            "mcp:x",
            &SignInRequest {
                resource: &resource,
                client_id: "client-1",
                scopes: &["x.read".into()],
            },
            &browser,
        )
        .await
        .unwrap();
    assert_eq!(status.email.as_deref(), Some("me@example.com"));

    let opened = browser.0.lock().unwrap().clone().unwrap();
    let u = url::Url::parse(&opened).unwrap();
    let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
    assert!(opened.starts_with(&format!("{url}/as/authorize?tenant=1&")));
    assert_eq!(q["prompt"], "consent");
    assert_eq!(q["access_type"], "offline");
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["scope"], "x.read openid email");
    assert_eq!(q["resource"], resource);
    assert_eq!(q["client_id"], "client-1");

    // Tokens are in the Keychain items, nowhere else.
    let items = keychain.0.lock().unwrap().clone();
    assert_eq!(
        items.keys().collect::<Vec<_>>(),
        ["mcp:x:client_secret", "mcp:x:oauth"]
    );
    assert!(items["mcp:x:oauth"].contains("refresh-1"));

    // Expired at once: the first use refreshes, concurrent callers share it, the next use does not.
    let (a, b) = tokio::join!(
        store.signed_in_token("mcp:x"),
        store.signed_in_token("mcp:x")
    );
    assert_eq!(a.unwrap().as_deref(), Some("access-2"));
    assert_eq!(b.unwrap().as_deref(), Some("access-2"));
    assert_eq!(
        store.signed_in_token("mcp:x").await.unwrap().as_deref(),
        Some("access-2")
    );
    let refreshes = log
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.body.contains("grant_type=refresh_token"))
        .count();
    assert_eq!(refreshes, 1);
    // The refresh kept the refresh token the server omitted.
    assert!(keychain.0.lock().unwrap()["mcp:x:oauth"].contains("refresh-1"));

    // A new store reads the sign-in back from the Keychain.
    let mut reopened = AuthStore::in_memory();
    reopened.signins = Some(keychain.clone());
    assert_eq!(
        reopened
            .sign_in_status("mcp:x")
            .unwrap()
            .unwrap()
            .email
            .as_deref(),
        Some("me@example.com")
    );

    store.sign_out("mcp:x").unwrap();
    assert_eq!(store.sign_in_status("mcp:x").unwrap(), None);
    assert_eq!(store.signed_in_token("mcp:x").await.unwrap(), None);
    assert_eq!(
        keychain.0.lock().unwrap().keys().collect::<Vec<_>>(),
        ["mcp:x:client_secret"]
    );
}

#[tokio::test]
async fn refresh_failure_says_to_sign_in_again() {
    let (url, _) = serve(json_handler(|_| {
        (400, r#"{"error":"invalid_grant"}"#.into())
    }))
    .await;
    let store = AuthStore::in_memory();
    store
        .save_signed_in(
            "mcp:y",
            SignedIn {
                access: "old".into(),
                refresh: "r".into(),
                expires: 0,
                token_url: format!("{url}/token"),
                client_id: "c".into(),
                resource: format!("{url}/mcp"),
                email: None,
            },
        )
        .unwrap();
    let err = store.signed_in_token("mcp:y").await.unwrap_err();
    assert!(err.to_string().contains("Sign in again"), "{err}");
}

#[test]
fn sign_ins_use_the_keychain_in_every_build_and_llm_credentials_do_not_move() {
    let dir = tempfile::tempdir().unwrap();
    let store = AuthStore::open(&dir.path().join("auth.json"), "test.service").unwrap();
    let available = ioti_platform::secrets::available();
    assert_eq!(store.signins.is_some(), available);
    let env = crate::env_var("HARNESS_KEYCHAIN");
    assert_eq!(
        store.secrets.is_some(),
        available && super::super::secrets::use_keychain(env.as_deref(), cfg!(debug_assertions))
    );
}
