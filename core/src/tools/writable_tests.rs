//! `ToolCx::writable`: the directories besides the working directory where `write` and `edit` may write.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::{fs, search};
use crate::agent::{Tool, ToolCx, ToolOutput};

/// A working directory `work`, a project `proj` with `src/lib.rs`, a neighbour `proj-other` whose name starts
/// like the project's, and `outside`, each with a file.
struct Dirs {
    _tmp: tempfile::TempDir,
    work: PathBuf,
    proj: PathBuf,
    other: PathBuf,
    outside: PathBuf,
}

fn dirs() -> Dirs {
    let tmp = tempfile::tempdir().unwrap();
    let root = ioti_platform::fs::canonicalize(tmp.path()).unwrap();
    let [work, proj, other, outside] =
        ["work", "proj", "proj-other", "outside"].map(|n| root.join(n));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(proj.join("src/lib.rs"), "fn needle() {}\nfn other() {}\n").unwrap();
    std::fs::write(other.join("x.txt"), "x\n").unwrap();
    std::fs::write(outside.join("x.txt"), "x\n").unwrap();
    Dirs {
        _tmp: tmp,
        work,
        proj,
        other,
        outside,
    }
}

fn cx(work: &Path, writable: Vec<PathBuf>) -> ToolCx {
    ToolCx {
        thread_id: 11_901,
        cwd: work.to_path_buf(),
        cancel: CancellationToken::new(),
        spill_dir: None,
        model: None,
        writable,
    }
}

async fn call(name: &str, args: serde_json::Value, cx: &ToolCx) -> ToolOutput {
    let tool: Arc<dyn Tool> = match name {
        "read" => Arc::new(fs::Read),
        "write" => Arc::new(fs::Write),
        "edit" => Arc::new(fs::Edit),
        "grep" => Arc::new(search::Grep::default()),
        _ => unreachable!("{name}"),
    };
    tool.call(args, cx).await
}

fn text(out: &ToolOutput) -> String {
    out.content
        .iter()
        .map(|c| match c {
            ioti_router::Content::Text { text } => text.as_str(),
            _ => "",
        })
        .collect()
}

fn first_line(out: &ToolOutput) -> String {
    let text = text(out);
    assert!(!out.is_error, "{text}");
    text.lines().next().unwrap().to_owned()
}

/// A file of an allowed directory, named by its absolute path, is tagged by `read` and `grep`; `edit` patches it
/// under either tag and `write` creates files there. Relative paths still resolve against the working directory.
#[tokio::test]
async fn an_allowed_directory_is_read_tagged_edited_and_written() {
    let d = dirs();
    let cx = cx(&d.work, vec![d.proj.clone()]);
    let lib = d.proj.join("src").join("lib.rs");
    let shown = lib.display().to_string();

    let head = first_line(&call("read", json!({ "path": shown }), &cx).await);
    assert!(head.starts_with(&format!("[{shown}#")), "{head}");
    let out = call(
        "edit",
        json!({"input": format!("{head}\nPUT 1.=1:\n+fn needle() -> u8 {{ 1 }}\n")}),
        &cx,
    )
    .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(&lib).unwrap(),
        "fn needle() -> u8 { 1 }\nfn other() {}\n"
    );

    let out = call(
        "grep",
        json!({"pattern": "other", "path": d.proj.display().to_string()}),
        &cx,
    )
    .await;
    let head = first_line(&out);
    assert!(head.starts_with(&format!("[{shown}#")), "{}", text(&out));
    assert!(text(&out).contains("*2:fn other() {}"), "{}", text(&out));
    let out = call(
        "edit",
        json!({"input": format!("{head}\nPUT 2.=2:\n+fn other() -> u8 {{ 2 }}\n")}),
        &cx,
    )
    .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(&lib).unwrap(),
        "fn needle() -> u8 { 1 }\nfn other() -> u8 { 2 }\n"
    );

    let new = d.proj.join("docs").join("new.md");
    let out = call(
        "write",
        json!({"path": new.display().to_string(), "content": "new\n"}),
        &cx,
    )
    .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(std::fs::read_to_string(&new).unwrap(), "new\n");

    let out = call("write", json!({"path": "rel.txt", "content": "r\n"}), &cx).await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(d.work.join("rel.txt")).unwrap(),
        "r\n"
    );
    assert!(!d.proj.join("rel.txt").exists());
}

/// Directories that are not allowed stay closed: elsewhere, a neighbour whose name only starts like the allowed
/// one's, and paths that leave the allowed directory through `..` or a symlink. The refusal names the directories.
#[tokio::test]
async fn writes_outside_the_allowed_directories_are_refused() {
    let d = dirs();
    let cx = cx(&d.work, vec![d.proj.clone()]);
    let mut paths = vec![
        d.outside.join("x.txt").display().to_string(),
        d.other.join("x.txt").display().to_string(),
        format!("{}/../outside/x.txt", d.proj.display()),
        "../outside/x.txt".to_string(),
        "../proj-other/x.txt".to_string(),
    ];
    if ioti_platform::fs::symlinks_allowed(&d.proj) {
        ioti_platform::fs::symlink(&d.outside, d.proj.join("link")).unwrap();
        paths.push(d.proj.join("link").join("x.txt").display().to_string());
        paths.push(d.proj.join("link").join("new.txt").display().to_string());
    }
    for path in paths {
        let out = call("write", json!({"path": path, "content": "pwned\n"}), &cx).await;
        let msg = text(&out);
        assert!(out.is_error, "{path}: {msg}");
        assert!(
            msg.contains(&format!(
                "outside the working directory {} and the other directories where `write` and `edit` can write ({})",
                d.work.display(),
                d.proj.display()
            )),
            "{msg}"
        );
        // `read` shows the file without a tag, since `edit` cannot write it.
        if std::path::Path::new(&path).is_absolute() && std::path::Path::new(&path).exists() {
            let head = first_line(&call("read", json!({ "path": path }), &cx).await);
            assert!(!head.contains('#'), "{head}");
        }
    }
    assert_eq!(
        std::fs::read_to_string(d.outside.join("x.txt")).unwrap(),
        "x\n"
    );
    assert_eq!(
        std::fs::read_to_string(d.other.join("x.txt")).unwrap(),
        "x\n"
    );
    assert!(!d.outside.join("new.txt").exists());

    // A relative or empty entry opens nothing.
    let cx = self::cx(&d.work, vec![PathBuf::new(), PathBuf::from("outside")]);
    let path = d.outside.join("x.txt").display().to_string();
    let out = call("write", json!({"path": path, "content": "pwned\n"}), &cx).await;
    assert!(out.is_error, "{}", text(&out));
}

/// Without allowed directories, `write` and `edit` refuse everything outside the working directory as before.
#[tokio::test]
async fn without_allowed_directories_writes_stay_in_the_working_directory() {
    let d = dirs();
    let cx = cx(&d.work, Vec::new());
    let shown = d.proj.join("src").join("lib.rs").display().to_string();

    let head = first_line(&call("read", json!({ "path": shown }), &cx).await);
    assert_eq!(head, format!("[{shown}]"));
    let out = call("write", json!({"path": shown, "content": "pwned\n"}), &cx).await;
    let msg = text(&out);
    assert!(out.is_error, "{msg}");
    assert_eq!(
        msg,
        format!(
            "`{shown}` is outside the working directory {}, where `write` and `edit` cannot write. Use a path inside it (relative paths resolve against it).",
            d.work.display()
        )
    );
    assert_eq!(
        std::fs::read_to_string(&shown).unwrap(),
        "fn needle() {}\nfn other() {}\n"
    );
}
