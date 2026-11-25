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
    assert!(image::schema().to_string().len() + image::DESCRIPTION.len() < 4_000);
    assert_eq!(names().len(), 9);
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
    let dir = tempfile::tempdir().unwrap();
    let core =
        crate::projects::tests::core_with(Arc::new(router::ScriptedLlm::default()), dir.path());
    assert_eq!(names(super::configured(&core, 1, &[])), super::names());
    assert!(super::names().contains(&"image_generate".to_string()));
    assert_eq!(
        names(super::configured(&core, 1, &["edit".into(), "bash".into()])),
        ["bash", "edit"]
    );
}

/// A core whose catalog has the chat test model and one image model, plus a bot.
fn image_setup(
    dir: &Path,
    image_role: Option<&str>,
) -> (Arc<crate::Core>, Arc<router::ScriptedLlm>, crate::bots::Bot) {
    use crate::projects::tests::test_model;
    let image = router::Model {
        provider: "openai".into(),
        id: "gpt-image-2.5-flare".into(),
        kind: Some("image".into()),
        ..test_model()
    };
    let llm = Arc::new(router::ScriptedLlm::default());
    let core = crate::Core::open_in_memory(
        dir.to_path_buf(),
        llm.clone(),
        Arc::new(router::Catalog::from_models(vec![test_model(), image])),
    )
    .unwrap();
    let mut roles = crate::roles::Roles::new();
    if let Some(m) = image_role {
        roles.insert(
            "image".into(),
            crate::roles::RoleSpec {
                model: Some(m.into()),
                effort: None,
            },
        );
    }
    let bot = crate::bots::create(
        &core,
        &crate::bots::BotInput {
            name: "b".into(),
            model: "test/m".into(),
            model_roles: roles,
            ..Default::default()
        },
    )
    .unwrap();
    (core, llm, bot)
}

#[tokio::test]
async fn image_generate_saves_files_and_records_stats() {
    let dir = tempfile::tempdir().unwrap();
    let (core, llm, bot) = image_setup(dir.path(), Some("openai/gpt-image-2.5-flare"));
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut c = cx(&work);
    c.spill_dir = Some(dir.path().join("tool-outputs/1"));
    let t = image::ImageGenerate {
        core: core.clone(),
        bot_id: bot.id,
    };
    let out = t
        .call(json!({"prompt": "a red fox", "n": 2, "dir": "art"}), &c)
        .await;
    assert!(!out.is_error, "{}", text(&out));
    let body = text(&out);
    assert!(
        body.contains("Generated 2 images with openai/gpt-image-2.5-flare"),
        "{body}"
    );
    let paths: Vec<&str> = body.lines().filter(|l| l.ends_with(".png")).collect();
    assert_eq!(paths.len(), 4, "{body}");
    for p in &paths {
        assert_eq!(std::fs::read(p).unwrap(), router::scripted::SCRIPTED_IMAGE);
    }
    assert!(paths[0].contains("tool-outputs/1/image-"));
    assert!(paths[2].contains("/work/art/image-"));
    assert_eq!(*llm.image_prompts.lock().unwrap(), ["a red fox"]);
    let kind: String = core
        .db
        .with(|c| Ok(c.query_row("SELECT thread_kind FROM requests", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(kind, "image");
}

#[tokio::test]
async fn image_generate_needs_an_image_role_model() {
    let dir = tempfile::tempdir().unwrap();
    let (core, llm, bot) = image_setup(dir.path(), None);
    let t = image::ImageGenerate {
        core,
        bot_id: bot.id,
    };
    let out = t.call(json!({"prompt": "a fox"}), &cx(dir.path())).await;
    assert!(out.is_error);
    assert!(text(&out).contains("`image` role"), "{}", text(&out));
    assert!(llm.image_prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_shared_user_md_is_writable_from_a_bot_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("bots/1");
    std::fs::create_dir_all(&work).unwrap();
    let mut c = cx(&work);
    c.spill_dir = Some(dir.path().join("tool-outputs/1"));
    let out = tool("write")
        .call(
            json!({"path": "../../USER.md", "content": "- likes tea\n"}),
            &c,
        )
        .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("USER.md")).unwrap(),
        "- likes tea\n"
    );
    // Only that file: its neighbours stay outside.
    let out = tool("write")
        .call(json!({"path": "../../OTHER.md", "content": "x"}), &c)
        .await;
    assert!(out.is_error, "{}", text(&out));
}
