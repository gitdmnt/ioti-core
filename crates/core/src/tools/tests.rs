use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::*;

fn cx(dir: &Path) -> ToolCx {
    ToolCx {
        thread_id: 1,
        cwd: dir.to_path_buf(),
        cancel: CancellationToken::new(),
        spill_dir: None,
        web: None,
    }
}

fn tool(name: &str) -> Arc<dyn Tool> {
    coding_tools()
        .into_iter()
        .find(|t| t.def().name == name)
        .unwrap()
}

fn text(out: &ToolOutput) -> String {
    out.content
        .iter()
        .map(|c| match c {
            router::Content::Text { text } => text.as_str(),
            _ => "",
        })
        .collect()
}

#[tokio::test]
async fn edit_requires_unique_match() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), "a = 1\nb = 1\n").unwrap();
    let cx = cx(dir.path());
    let edit = tool("edit");

    let out = edit
        .call(
            json!({"path": "f.txt", "old_string": "= 1", "new_string": "= 2"}),
            &cx,
        )
        .await;
    assert!(out.is_error);
    assert!(
        text(&out).contains("occurs 2 times")
            && text(&out).contains("Include more surrounding lines"),
        "{}",
        text(&out)
    );

    let out = edit
        .call(
            json!({"path": "f.txt", "old_string": "zzz", "new_string": "y"}),
            &cx,
        )
        .await;
    assert!(out.is_error && text(&out).contains("Re-read the file"));

    let out = edit
        .call(
            json!({"path": "f.txt", "old_string": "b = 1", "new_string": "b = 2"}),
            &cx,
        )
        .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
        "a = 1\nb = 2\n"
    );
}

#[tokio::test]
async fn paths_are_confined_to_cwd() {
    let dir = tempfile::tempdir().unwrap();
    let cx = cx(dir.path());
    for path in ["../escape.txt", "/etc/passwd", "sub/../../x"] {
        let out = tool("write")
            .call(json!({"path": path, "content": "x"}), &cx)
            .await;
        assert!(
            out.is_error && text(&out).contains("outside the working directory"),
            "{path}: {}",
            text(&out)
        );
    }
    let out = tool("write")
        .call(json!({"path": "sub/ok.txt", "content": "hi"}), &cx)
        .await;
    assert!(!out.is_error, "{}", text(&out));
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc", dir.path().join("link")).unwrap();
        let out = tool("read").call(json!({"path": "link/hosts"}), &cx).await;
        assert!(
            out.is_error && text(&out).contains("outside"),
            "{}",
            text(&out)
        );
    }
}

#[tokio::test]
async fn read_pages_with_line_numbers() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), "one\ntwo\nthree\n").unwrap();
    let out = tool("read")
        .call(
            json!({"path": "f.txt", "offset": 2, "limit": 1}),
            &cx(dir.path()),
        )
        .await;
    assert_eq!(
        text(&out),
        "2\ttwo\n[Showing lines 2-2 of 3. Call read with offset=3 to continue.]"
    );
}

#[tokio::test]
async fn grep_and_glob_respect_gitignore() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".gitignore"), "ignored/\n").unwrap();
    std::fs::create_dir_all(dir.path().join("ignored")).unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("ignored/x.rs"), "fn needle() {}").unwrap();
    std::fs::write(
        dir.path().join("src/a.rs"),
        "fn main() {}\nfn needle() {}\n",
    )
    .unwrap();
    let cx = cx(dir.path());

    let out = tool("grep")
        .call(json!({"pattern": "needle\\(", "glob": "**/*.rs"}), &cx)
        .await;
    assert_eq!(text(&out), "src/a.rs:2: fn needle() {}");
    let out = tool("glob").call(json!({"pattern": "**/*.rs"}), &cx).await;
    assert_eq!(text(&out), "src/a.rs");
    let out = tool("grep").call(json!({"pattern": "("}), &cx).await;
    assert!(out.is_error && text(&out).contains("Invalid regex"));
}

#[tokio::test]
async fn bash_runs_in_cwd_and_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let cx = cx(dir.path());
    let out = tool("bash")
        .call(json!({"command": "echo hi > f && cat f && exit 3"}), &cx)
        .await;
    assert!(out.is_error);
    assert_eq!(text(&out), "hi\n\n[exit code 3]");
    let started = std::time::Instant::now();
    let out = tool("bash")
        .call(json!({"command": "sleep 30", "timeout": 1}), &cx)
        .await;
    assert!(out.is_error && text(&out).contains("timed out"));
    assert!(started.elapsed().as_secs() < 10);
}

#[test]
fn descriptions_are_short() {
    for t in coding_tools() {
        assert!(t.def().description.len() < 4_000);
    }
    assert_eq!(names().len(), 8);
}

#[tokio::test]
async fn read_and_grep_reach_only_this_threads_spill_dir() {
    let dir = tempfile::tempdir().unwrap();
    let (work, mine, other) = (
        dir.path().join("work"),
        dir.path().join("spill/1"),
        dir.path().join("spill/2"),
    );
    for d in [&work, &mine, &other] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(mine.join("c1.txt"), "alpha\nbeta\n").unwrap();
    std::fs::write(other.join("c1.txt"), "secret\n").unwrap();
    let cx = ToolCx {
        spill_dir: Some(mine.clone()),
        ..cx(&work)
    };
    let mine_file = mine.join("c1.txt").display().to_string();

    let out = tool("read")
        .call(json!({"path": mine_file, "offset": 2}), &cx)
        .await;
    assert_eq!(text(&out), "2\tbeta\n");
    let out = tool("grep")
        .call(json!({"pattern": "alp", "path": mine_file}), &cx)
        .await;
    assert!(
        !out.is_error && text(&out).ends_with(":1: alpha"),
        "{}",
        text(&out)
    );

    let other_file = other.join("c1.txt").display().to_string();
    let escape = format!("{}/../2/c1.txt", mine.display());
    for (name, args) in [
        ("read", json!({"path": other_file})),
        ("read", json!({"path": escape})),
        ("grep", json!({"pattern": "secret", "path": other_file})),
        ("write", json!({"path": mine_file, "content": "x"})),
        (
            "edit",
            json!({"path": mine_file, "old_string": "alpha", "new_string": "x"}),
        ),
        (
            "glob",
            json!({"pattern": "*", "path": mine.display().to_string()}),
        ),
    ] {
        let out = tool(name).call(args, &cx).await;
        assert!(
            out.is_error && text(&out).contains("outside the working directory"),
            "{name}: {}",
            text(&out)
        );
    }
    // Without a spill dir nothing outside cwd is readable.
    let out = tool("read")
        .call(
            json!({"path": mine_file}),
            &super::super::agent::ToolCx {
                spill_dir: None,
                web: None,
                ..cx.clone()
            },
        )
        .await;
    assert!(out.is_error);
}

#[test]
fn configured_filters_coding_tools() {
    let names = |v: Vec<Arc<dyn Tool>>| -> Vec<String> {
        crate::agent::tool_defs(&v)
            .into_iter()
            .map(|d| d.name)
            .collect()
    };
    assert_eq!(names(super::configured(&[])), super::names());
    assert_eq!(
        names(super::configured(&["edit".into(), "bash".into()])),
        ["bash", "edit"]
    );
}
