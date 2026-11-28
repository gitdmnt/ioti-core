#[cfg(test)]
#[path = "antigravity_cli_binary_tests.rs"]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha512};
use tokio::io::AsyncWriteExt;

const MANIFEST: &str =
    "https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests";
const MAX_DOWNLOAD: u64 = 1024 * 1024 * 1024;
static INSTALL_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

#[derive(Deserialize)]
struct Manifest {
    version: String,
    url: String,
    sha512: String,
}

pub(crate) async fn resolve() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PI_AGY_PATH") {
        return Ok(path.into());
    }
    let _lock = INSTALL_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await;
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .ok_or_else(|| anyhow!("Cannot locate the Antigravity CLI cache"))?;
    let root = PathBuf::from(home).join(".ioti/antigravity-cli/bin");
    tokio::fs::create_dir_all(&root).await?;
    let record = root.join("install.json");
    let previous: Option<Manifest> = tokio::fs::read(&record)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    if let Some(ref previous) = previous
        && validate(previous).is_ok()
    {
        let path = binary_path(&root, &previous.version);
        if path.is_file() {
            if stale(&record) {
                let root = root.clone();
                tokio::spawn(async move {
                    let _lock = INSTALL_LOCK
                        .get_or_init(|| tokio::sync::Mutex::new(()))
                        .lock()
                        .await;
                    if stale(&root.join("install.json")) {
                        let _ = install(&root).await;
                    }
                });
            }
            return Ok(path);
        }
    }
    install(&root).await
}

/// Starts agy so it keeps tokens in `<gemini-dir>/antigravity-cli`, never in the
/// user's keychain. agy 1.5.16 and later ignore `SSH_TTY` on macOS while the
/// login keychain is unlocked and honor only `AGY_CLI_FORCE_FILE_TOKEN_STORAGE`;
/// older releases take `SSH_TTY` as the headless marker.
pub(crate) fn command(binary: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(binary);
    command
        .env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
        .env("SSH_TTY", "ioti-agy-file-auth")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "1");
    command
}

fn stale(record: &Path) -> bool {
    std::fs::metadata(record)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|elapsed| elapsed >= Duration::from_secs(24 * 60 * 60))
}

async fn install(root: &Path) -> Result<PathBuf> {
    let record = root.join("install.json");
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()?;
    let platform = platform_key()?;
    let manifest: Manifest = tokio::time::timeout(Duration::from_secs(30), async {
        client
            .get(format!("{MANIFEST}/{platform}.json"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    })
    .await
    .map_err(|_| anyhow!("Antigravity CLI manifest timed out"))?
    .map_err(|_| anyhow!("Antigravity CLI manifest could not be downloaded"))?;
    validate(&manifest)?;
    let target = binary_path(root, &manifest.version);
    if !target.is_file() {
        download(&client, &manifest, &target).await?;
    }
    let record_data =
        serde_json::json!({"version":manifest.version,"url":manifest.url,"sha512":manifest.sha512});
    let temporary = root.join(format!("install-{}.tmp", crate::auth::oauth::uuid_v4()));
    tokio::fs::write(&temporary, serde_json::to_vec(&record_data)?).await?;
    tokio::fs::rename(&temporary, &record).await?;
    Ok(target)
}

fn binary_path(root: &Path, version: &str) -> PathBuf {
    root.join(version)
        .join(if cfg!(windows) { "agy.exe" } else { "agy" })
}

fn platform_key() -> Result<String> {
    let cpu = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => bail!("Antigravity CLI does not support this CPU"),
    };
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "windows",
        "linux" => "linux",
        "android" => "android",
        _ => bail!("Antigravity CLI does not support this operating system"),
    };
    let musl = if os == "linux"
        && Path::new(&format!(
            "/lib/libc.musl-{}.so.1",
            if cpu == "amd64" { "x86_64" } else { "aarch64" }
        ))
        .exists()
    {
        "_musl"
    } else {
        ""
    };
    Ok(format!("{os}_{cpu}{musl}"))
}

fn validate(m: &Manifest) -> Result<()> {
    if !m.version.starts_with(|c: char| c.is_ascii_digit())
        || !m
            .version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    {
        bail!("Invalid Antigravity CLI version");
    }
    let url =
        url::Url::parse(&m.url).map_err(|_| anyhow!("Invalid Antigravity CLI download URL"))?;
    if url.scheme() != "https"
        || url.host_str() != Some("storage.googleapis.com")
        || url.username() != ""
        || url.password().is_some()
    {
        bail!("Invalid Antigravity CLI download URL");
    }
    if m.sha512.len() != 128 || !m.sha512.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("Invalid Antigravity CLI checksum");
    }
    Ok(())
}

async fn download(client: &reqwest::Client, manifest: &Manifest, target: &Path) -> Result<()> {
    let response = client
        .get(&manifest.url)
        .send()
        .await
        .map_err(|_| anyhow!("Antigravity CLI download failed"))?
        .error_for_status()
        .map_err(|_| anyhow!("Antigravity CLI download failed"))?;
    let dir = target
        .parent()
        .ok_or_else(|| anyhow!("Invalid Antigravity CLI installation path"))?;
    tokio::fs::create_dir_all(dir).await?;
    let temp = tempfile::Builder::new()
        .prefix("agy-download-")
        .tempfile_in(dir)?;
    let mut file = tokio::fs::File::from_std(temp.reopen()?);
    let mut stream = response.bytes_stream();
    let mut hash = Sha512::new();
    let mut total = 0u64;
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(60), stream.next())
        .await
        .map_err(|_| anyhow!("Antigravity CLI download stalled"))?
    {
        let chunk = chunk.map_err(|_| anyhow!("Antigravity CLI download failed"))?;
        total = total.saturating_add(chunk.len() as u64);
        if total > MAX_DOWNLOAD {
            bail!("Antigravity CLI download exceeded its size limit");
        }
        hash.update(&chunk);
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    if crate::auth::oauth::hex(&hash.finalize()) != manifest.sha512.to_ascii_lowercase() {
        bail!("Antigravity CLI checksum mismatch");
    }
    let staged = tempfile::Builder::new()
        .prefix("agy-install-")
        .tempfile_in(dir)?;
    if url::Url::parse(&manifest.url)?.path().ends_with(".tar.gz") {
        let input = temp.reopen()?;
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(input));
        let mut found = false;
        for entry in archive
            .entries()
            .context("Invalid Antigravity CLI archive")?
        {
            let mut entry = entry.context("Invalid Antigravity CLI archive")?;
            if entry.path()?.as_ref() == Path::new("antigravity")
                && entry.header().entry_type().is_file()
            {
                if entry.size() > MAX_DOWNLOAD {
                    bail!("Antigravity CLI executable exceeded its size limit");
                }
                std::io::copy(&mut entry, &mut staged.reopen()?)?;
                found = true;
                break;
            }
        }
        if !found {
            bail!("Antigravity CLI archive has no executable");
        }
    } else {
        std::fs::copy(temp.path(), staged.path())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o755))?;
    }
    staged
        .persist(target)
        .map_err(|_| anyhow!("Cannot install Antigravity CLI"))?;
    Ok(())
}
