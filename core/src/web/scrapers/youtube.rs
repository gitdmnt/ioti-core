//! YouTube videos: Parallel extract when configured, else metadata and transcript via yt-dlp
//! (omp `web/scrapers/youtube.ts`). yt-dlp is used only when already on `PATH`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use futures::future::BoxFuture;
use regex::Regex;
use serde_json::Value;
use tokio::time::Instant;

use crate::web::WebCx;
use crate::web::http::{
    Aborted, RenderResult, ResultOpts, build_result, cancellable, format_media_duration,
    format_number, now_iso,
};
use crate::web::search::types::SearchError;
use crate::web::services::parallel::{
    ParallelExtractOptions, extract_with_parallel, find_parallel_api_key,
    get_parallel_extract_content,
};

struct YouTubeUrl {
    video_id: String,
}

fn is_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_youtube_url(url: &str) -> Option<YouTubeUrl> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    let path = parsed.path();
    let yt_host = host == "youtube.com" || host == "m.youtube.com";

    if yt_host
        && path == "/watch"
        && let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "v")
        && !v.is_empty()
    {
        return Some(YouTubeUrl {
            video_id: v.into_owned(),
        });
    }
    if yt_host {
        static EMBED: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^/(v|embed)/([a-zA-Z0-9_-]{11})").unwrap());
        if let Some(c) = EMBED.captures(path) {
            return Some(YouTubeUrl {
                video_id: c[2].to_string(),
            });
        }
    }
    if host == "youtu.be" {
        let id = path[1..].split('/').next().unwrap_or("");
        if is_video_id(id) {
            return Some(YouTubeUrl {
                video_id: id.to_string(),
            });
        }
    }
    if host == "youtube.com" && path.starts_with("/shorts/") {
        let id = path.replacen("/shorts/", "", 1);
        let id = id.split('/').next().unwrap_or("");
        if is_video_id(id) {
            return Some(YouTubeUrl {
                video_id: id.to_string(),
            });
        }
    }
    None
}

/// VTT subtitles → plain text, dropping cue metadata and consecutive duplicate lines.
fn clean_vtt_to_text(vtt: &str) -> String {
    static TS_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d{2}:\d{2}").unwrap());
    static UUID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-f0-9-]{36}$").unwrap());
    static NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+$").unwrap());
    static INLINE_TS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"<\d{2}:\d{2}:\d{2}\.\d{3}>").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"</?[^>]+>").unwrap());
    static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

    let mut out: Vec<String> = Vec::new();
    let mut last = String::new();
    for line in vtt.split('\n') {
        if line.starts_with("WEBVTT")
            || line.starts_with("Kind:")
            || line.starts_with("Language:")
            || TS_LINE.is_match(line)
            || UUID.is_match(line)
            || NUM.is_match(line)
            || line.contains("-->")
            || line.trim().is_empty()
        {
            continue;
        }
        let cleaned = INLINE_TS.replace_all(line, "");
        let cleaned = TAG.replace_all(&cleaned, "");
        let cleaned = cleaned.trim();
        if !cleaned.is_empty() && cleaned != last {
            out.push(cleaned.to_string());
            last = cleaned.to_string();
        }
    }
    WS.replace_all(&out.join(" "), " ").trim().to_string()
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// Files in `base`'s directory whose names start with `base`'s file name (and end with `suffix`).
fn matching_files(base: &Path, suffix: &str) -> Vec<PathBuf> {
    let (Some(dir), Some(prefix)) = (base.parent(), base.file_name().and_then(|n| n.to_str()))
    else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            (name.starts_with(prefix) && name.ends_with(suffix)).then(|| e.path())
        })
        .collect();
    files.sort();
    files
}

struct ExecOut {
    stdout: String,
    ok: bool,
}

/// Run a command until it exits or `deadline` passes (`None` then); cancellation kills it.
async fn exec(
    program: &Path,
    args: &[&str],
    deadline: Instant,
    cx: &WebCx,
) -> Result<Option<ExecOut>, Aborted> {
    let child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let Ok(child) = child else {
        return Ok(Some(ExecOut {
            stdout: String::new(),
            ok: false,
        }));
    };
    let run = tokio::time::timeout_at(deadline, child.wait_with_output());
    Ok(match cancellable(&cx.cancel, run).await? {
        Ok(Ok(out)) => Some(ExecOut {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            ok: out.status.success(),
        }),
        Ok(Err(_)) => Some(ExecOut {
            stdout: String::new(),
            ok: false,
        }),
        Err(_) => None,
    })
}

const SUB_LANGS: &str = "en,en-US,en-GB";

pub fn handle<'a>(
    url: &'a str,
    timeout: f64,
    cx: &'a WebCx,
) -> BoxFuture<'a, Result<Option<RenderResult>, Aborted>> {
    Box::pin(async move {
        if cx.cancel.is_cancelled() {
            return Err(Aborted);
        }
        let Some(yt) = parse_youtube_url(url) else {
            return Ok(None);
        };
        let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(0.001));
        let fetched_at = now_iso();
        let mut notes: Vec<String> = Vec::new();
        let video_url = format!("https://www.youtube.com/watch?v={}", yt.video_id);

        // Prefer Parallel extract when it sits in the reader chain and credentials exist.
        let pref = cx
            .env
            .setting::<String>("providers.fetch")
            .unwrap_or_else(|| "auto".into());
        if (pref == "auto" || pref == "parallel") && find_parallel_api_key(&cx.env).await.is_some()
        {
            let opts = ParallelExtractOptions {
                objective: Some("Extract the main content of this YouTube video page".into()),
                excerpts: Some(true),
                full_content: Some(false),
                ..Default::default()
            };
            let urls = [video_url.clone()];
            match tokio::time::timeout_at(deadline, extract_with_parallel(&urls, &opts, cx)).await {
                Ok(Ok(res)) => {
                    if let Some(doc) = res.results.first() {
                        let content = get_parallel_extract_content(doc);
                        if content.trim().chars().count() > 100 {
                            return Ok(Some(build_result(
                                &content,
                                ResultOpts {
                                    url,
                                    final_url: Some(&video_url),
                                    method: "parallel",
                                    fetched_at: &fetched_at,
                                    notes: vec!["Used Parallel extract for YouTube".into()],
                                    ..Default::default()
                                },
                            )));
                        }
                    }
                }
                Ok(Err(SearchError::Aborted)) => return Err(Aborted),
                _ => {
                    if cx.cancel.is_cancelled() {
                        return Err(Aborted);
                    }
                }
            }
        }

        let Some(ytdlp) = find_on_path("yt-dlp") else {
            return Ok(Some(RenderResult {
                url: url.into(),
                final_url: url.into(),
                content_type: "text/plain".into(),
                method: "youtube-no-ytdlp".into(),
                content: "YouTube video detected but yt-dlp could not be installed.".into(),
                fetched_at: now_iso(),
                truncated: false,
                notes: vec!["yt-dlp installation failed".into()],
            }));
        };

        // Unique base so concurrent scrapes of one video cannot overwrite each other's files.
        let tmp_base = std::env::temp_dir().join(format!(
            "yt-{}-{}{:08x}",
            yt.video_id,
            chrono::Utc::now().timestamp_millis(),
            rand::random::<u32>()
        ));
        let tmp_str = tmp_base.to_string_lossy().into_owned();
        let mut budget_exhausted = false;

        // Metadata and English manual subtitles in one process. `--no-simulate` is required:
        // `--dump-json` alone returns before writing subtitle files.
        let meta = exec(
            &ytdlp,
            &[
                "--dump-json",
                "--write-sub",
                "--sub-lang",
                SUB_LANGS,
                "--sub-format",
                "vtt",
                "--skip-download",
                "--no-simulate",
                "--no-warnings",
                "--no-playlist",
                "-o",
                &tmp_str,
                &video_url,
            ],
            deadline,
            cx,
        )
        .await;
        let meta = match meta {
            Err(e) => {
                cleanup(&tmp_base);
                return Err(e);
            }
            Ok(m) => m,
        };
        if meta.is_none() {
            budget_exhausted = true;
        }

        let mut title = "YouTube Video".to_string();
        let mut channel = String::new();
        let mut description = String::new();
        let mut duration = 0.0;
        let mut upload_date = String::new();
        let mut view_count = 0.0;
        let mut has_manual = false;
        let mut has_auto = false;
        // The JSON is parsed regardless of exit status: a failed subtitle transfer exits nonzero
        // after the JSON was printed.
        if let Some(m) = &meta
            && !m.stdout.trim().is_empty()
            && let Ok(v) = serde_json::from_str::<Value>(&m.stdout)
        {
            let str_of = |k: &str| {
                v.get(k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };
            let nonempty = |k: &str| {
                v.get(k)
                    .and_then(Value::as_object)
                    .is_some_and(|o| !o.is_empty())
            };
            title = str_of("title").unwrap_or(title);
            channel = str_of("channel")
                .or_else(|| str_of("uploader"))
                .unwrap_or_default();
            description = str_of("description").unwrap_or_default();
            duration = v.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
            upload_date = str_of("upload_date").unwrap_or_default();
            view_count = v.get("view_count").and_then(Value::as_f64).unwrap_or(0.0);
            has_manual = nonempty("subtitles");
            has_auto = nonempty("automatic_captions");
        }

        let formatted_date = if upload_date.len() == 8 && upload_date.is_ascii() {
            format!(
                "{}-{}-{}",
                &upload_date[..4],
                &upload_date[4..6],
                &upload_date[6..8]
            )
        } else {
            String::new()
        };

        let mut transcript = String::new();
        let mut transcript_source = "";
        if has_manual
            && let Some(file) = matching_files(&tmp_base, ".vtt").first()
            && let Ok(vtt) = std::fs::read_to_string(file)
        {
            transcript = clean_vtt_to_text(&vtt);
            transcript_source = "manual";
            notes.push("Using manual subtitles".into());
        }
        // Auto captions in a second process: with both flags yt-dlp prefers manual per language,
        // so a failed manual transfer would not fall back to auto.
        if transcript.is_empty() && has_auto {
            let auto = exec(
                &ytdlp,
                &[
                    "--write-auto-sub",
                    "--sub-lang",
                    SUB_LANGS,
                    "--sub-format",
                    "vtt",
                    "--skip-download",
                    "--no-warnings",
                    "--no-playlist",
                    "-o",
                    &tmp_str,
                    &video_url,
                ],
                deadline,
                cx,
            )
            .await;
            match auto {
                Err(e) => {
                    cleanup(&tmp_base);
                    return Err(e);
                }
                Ok(None) => budget_exhausted = true,
                Ok(Some(out)) if out.ok => {
                    if let Some(file) = matching_files(&tmp_base, ".vtt").first()
                        && let Ok(vtt) = std::fs::read_to_string(file)
                    {
                        transcript = clean_vtt_to_text(&vtt);
                        transcript_source = "auto-generated";
                        notes.push("Using auto-generated captions".into());
                    }
                }
                Ok(Some(_)) => {}
            }
        }
        cleanup(&tmp_base);

        // Only a user abort is fatal; an exhausted budget yields partial output.
        if cx.cancel.is_cancelled() {
            return Err(Aborted);
        }
        if budget_exhausted || Instant::now() >= deadline {
            notes.push("Fetch time budget exhausted; metadata/transcript may be incomplete".into());
        }

        let mut md = format!("# {title}\n\n");
        if !channel.is_empty() {
            md += &format!("**Channel:** {channel}\n");
        }
        if !formatted_date.is_empty() {
            md += &format!("**Uploaded:** {formatted_date}\n");
        }
        if duration > 0.0 {
            md += &format!("**Duration:** {}\n", format_media_duration(duration));
        }
        if view_count > 0.0 {
            md += &format!("**Views:** {}\n", format_number(view_count));
        }
        md += &format!("**Video ID:** {}\n\n", yt.video_id);
        if !description.is_empty() {
            // JS `length` counts UTF-16 units; chars are close enough for a preview cut.
            let preview = if description.encode_utf16().count() > 1000 {
                let cut: String = description.chars().take(1000).collect();
                format!("{cut}…")
            } else {
                description.clone()
            };
            md += &format!("---\n\n## Description\n\n{preview}\n\n");
        }
        if !transcript.is_empty() {
            md += &format!("---\n\n## Transcript ({transcript_source})\n\n{transcript}\n");
        } else {
            notes.push("No subtitles/captions available".into());
            md += "---\n\n*No transcript available for this video.*\n";
        }
        Ok(Some(build_result(
            &md,
            ResultOpts {
                url,
                final_url: Some(&video_url),
                method: "youtube",
                fetched_at: &fetched_at,
                notes,
                ..Default::default()
            },
        )))
    })
}

fn cleanup(base: &Path) {
    for f in matching_files(base, "") {
        let _ = std::fs::remove_file(f);
    }
}
