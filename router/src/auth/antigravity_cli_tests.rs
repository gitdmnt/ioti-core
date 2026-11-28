use super::*;
use futures::future::BoxFuture;
use std::sync::Mutex;

struct Ui(Mutex<Vec<String>>);
impl LoginUi for Ui {
    fn open_url(&self, url: &str) {
        self.0.lock().unwrap().push(url.to_string());
    }
    fn show_device_code(&self, _: &str, _: &str) {}
    fn prompt<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async { Ok("https://localhost/callback?code=example".into()) })
    }
}

#[test]
fn url_and_credentials_validation() {
    let url = format!("https://accounts.google.com/o/oauth2/auth?client_id={CLIENT_ID}");
    assert!(authorization_url(url.as_bytes()).unwrap().is_none());
    assert_eq!(
        authorization_url(format!("{url}\n").as_bytes()).unwrap(),
        Some(url)
    );
    assert!(authorization_url(b"https://accounts.google.com/a?client_id=wrong\n").is_err());
    assert!(authorization_code("one\ntwo").is_err());
    let valid = br#"{"auth_method":"consumer","token":{"access_token":"access","refresh_token":"refresh","expiry":"2030-01-01T00:00:00Z"},"id_token_email":"test@example.invalid"}"#;
    let parsed = parse_credentials(valid).unwrap();
    assert_eq!(parsed.email.as_deref(), Some("test@example.invalid"));
    assert!(parse_credentials(br#"{"auth_method":"consumer","token":{"access_token":"x","refresh_token":"__remote__","expiry":"2030-01-01T00:00:00Z"},"id_token_email":"a"}"#).is_err());
    assert!(parse_credentials(br#"{"auth_method":"consumer","token":{"access_token":"x","refresh_token":"y","expiry":"2030-01-01T00:00:00Z"}}"#).is_err());
    assert!(parse_credentials(br#"{"auth_method":"other","token":{"access_token":"x","refresh_token":"y","expiry":"2030-01-01T00:00:00Z"},"id_token_email":"a"}"#).is_err());
}

#[test]
fn refresh_rejects_bad_responses_and_identity_changes() {
    let cred = OAuthCred {
        refresh: "refresh".into(),
        account_id: Some("one".into()),
        ..Default::default()
    };
    assert!(refreshed(&serde_json::json!({"access_token":"new"}), &cred).is_err());
    assert!(refreshed(&serde_json::json!({"access_token":"new", "expires_in":3600, "refresh_token":"__remote__"}), &cred).is_err());
    let claims = URL_SAFE_NO_PAD.encode(br#"{"sub":"two"}"#);
    assert!(refreshed(&serde_json::json!({"access_token":"new", "expires_in":3600, "id_token":format!("x.{claims}.x")}), &cred).is_err());
    assert_eq!(
        refreshed(
            &serde_json::json!({"access_token":"new", "expires_in":3600}),
            &cred
        )
        .unwrap()
        .refresh,
        "refresh"
    );
}

#[cfg(unix)]
fn script(dir: &Path, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("agy");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[cfg(unix)]
#[tokio::test]
async fn mock_cli_login_and_failures() {
    let dir = tempfile::tempdir().unwrap();
    let ui = Ui(Mutex::new(Vec::new()));
    let missing = login_with(&dir.path().join("missing"), &ui)
        .await
        .unwrap_err()
        .to_string();
    assert!(missing.contains("could not be started"));
    // Like agy 1.5.16 and later on macOS: without the force variable the grant
    // goes to the keychain and the process still exits 0.
    let grant = dir.path().join("grant.json");
    let body = format!(
        r#"
        [ "$#" = 4 ] && [ "$1" = acp ] && [ "$2" = --login ] && [ "$3" = --gemini-dir ] || exit 2
        [ "$SSH_TTY" = ioti-agy-file-auth ] && [ "$AGY_CLI_DISABLE_AUTO_UPDATE" = 1 ] || exit 3
        printf 'https://accounts.google.com/auth?client_id={CLIENT_ID}\n' >&2
        read code
        [ "$code" = example ] || exit 4
        [ "$AGY_CLI_FORCE_FILE_TOKEN_STORAGE" = 1 ] || exit 0
        mkdir -p "$4/antigravity-cli"
        cat '{}' > "$4/antigravity-cli/antigravity-oauth-token"
    "#,
        grant.display()
    );
    let agy = script(dir.path(), &body);
    std::fs::write(&grant, br#"{"auth_method":"consumer","token":{"access_token":"fake-access","refresh_token":"fake-refresh","expiry":"2030-01-01T00:00:00Z"},"id_token_email":"fake@example.invalid"}"#).unwrap();
    let cred = login_with(&agy, &ui).await.unwrap();
    assert_eq!(cred.access, "fake-access");
    assert_eq!(ui.0.lock().unwrap().len(), 1);
    std::fs::write(&grant, "not json").unwrap();
    let err = login_with(&agy, &ui).await.unwrap_err().to_string();
    let retained = err.split("retained at ").nth(1).unwrap();
    assert!(Path::new(retained).join("antigravity-cli").is_dir());
    std::fs::remove_dir_all(retained).unwrap();
    let keychain = script(
        dir.path(),
        &body.replace("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "UNSET_VARIABLE"),
    );
    let err = login_with(&keychain, &ui).await.unwrap_err().to_string();
    assert!(err.contains("did not write its isolated credential file"));
    let agy = script(
        dir.path(),
        &format!(
            "printf 'https://accounts.google.com/auth?client_id={CLIENT_ID}\\n'; read code; echo fake-secret >&2; exit 1"
        ),
    );
    let err = login_with(&agy, &ui).await.unwrap_err().to_string();
    assert!(err.contains("sign-in failed"));
    assert!(!err.contains("fake-secret"));
}
