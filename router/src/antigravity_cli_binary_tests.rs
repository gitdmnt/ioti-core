use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn manifest(url: &str) -> Manifest {
    Manifest {
        version: "1.5.12".into(),
        url: url.into(),
        sha512: "a".repeat(128),
    }
}

#[test]
fn validates_manifest_and_platform_paths() {
    assert!(validate(&manifest("https://storage.googleapis.com/releases/agy")).is_ok());
    assert!(validate(&manifest("http://storage.googleapis.com/releases/agy")).is_err());
    assert!(
        validate(&manifest(
            "https://storage.googleapis.com.attacker.invalid/agy"
        ))
        .is_err()
    );
    let mut bad = manifest("https://storage.googleapis.com/releases/agy");
    bad.version = "../other".into();
    assert!(validate(&bad).is_err());
    bad.version = "1.5.12".into();
    bad.sha512 = "bad".into();
    assert!(validate(&bad).is_err());
}

#[tokio::test]
async fn verifies_download_before_installation() {
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut socket, _) = server.accept().await.unwrap();
            let mut buf = [0; 1024];
            let _ = socket.read(&mut buf).await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nbinary",
                )
                .await
                .unwrap();
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("agy");
    let mut m = manifest(&format!("http://{address}/agy"));
    let client = reqwest::Client::new();
    assert!(download(&client, &m, &target).await.is_err());
    assert!(!target.exists());
    m.sha512 = crate::auth::oauth::hex(&Sha512::digest(b"binary"));
    download(&client, &m, &target).await.unwrap();
    assert_eq!(std::fs::read(target).unwrap(), b"binary");
    task.await.unwrap();
}
