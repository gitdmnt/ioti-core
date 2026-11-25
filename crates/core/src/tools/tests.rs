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

/// The `[PATH#TAG]` header of a `read`/`write`/`edit` reply.
fn header(out: &ToolOutput) -> String {
    let text = text(out);
    assert!(!out.is_error, "{text}");
    text.lines().next().unwrap().to_owned()
}

async fn call(name: &str, args: serde_json::Value, cx: &ToolCx) -> ToolOutput {
    tool(name).call(args, cx).await
}

#[tokio::test]
async fn read_then_edit_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), "a = 1\nb = 1\nc = 1\n").unwrap();
    let cx = cx(dir.path());

    let out = call("read", json!({"path": "f.txt"}), &cx).await;
    let head = header(&out);
    assert_eq!(text(&out), format!("{head}\n1:a = 1\n2:b = 1\n3:c = 1"));
    assert!(
        head.starts_with("[f.txt#") && head.len() == "[f.txt#1A2B]".len(),
        "{head}"
    );

    let out = call(
        "edit",
        json!({"input": format!("{head}\nPUT 2.=2:\n+b = 2\n")}),
        &cx,
    )
    .await;
    let next = header(&out);
    assert_eq!(text(&out), format!("{next}\n1:a = 1\n2:b = 2\n3:c = 1"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
        "a = 1\nb = 2\nc = 1\n"
    );

    // The old header is stale for the line that changed; the reply says how to go on.
    let out = call(
        "edit",
        json!({"input": format!("{head}\nPUT 2.=2:\n+b = 3\n")}),
        &cx,
    )
    .await;
    assert!(
        out.is_error && text(&out).contains("file changed between read and edit"),
        "{}",
        text(&out)
    );
    let out = call(
        "edit",
        json!({"input": format!("{next}\nPUT 2.=2:\n+b = 3\n")}),
        &cx,
    )
    .await;
    assert!(!out.is_error, "{}", text(&out));

    // The former string-replace arguments are answered with the schema.
    let out = call(
        "edit",
        json!({"path": "f.txt", "old_string": "a", "new_string": "b"}),
        &cx,
    )
    .await;
    assert!(
        out.is_error && text(&out).contains("missing field `input`"),
        "{}",
        text(&out)
    );
}

#[tokio::test]
async fn write_tags_the_file_for_follow_up_edits() {
    let dir = tempfile::tempdir().unwrap();
    let cx = cx(dir.path());
    let out = call(
        "write",
        json!({"path": "new/n.txt", "content": "one\r\ntwo\r\n"}),
        &cx,
    )
    .await;
    let head = header(&out);
    assert_eq!(
        text(&out),
        format!("{head}\nSuccessfully wrote 10 bytes to new/n.txt")
    );
    // No read needed: the model wrote every line. CRLF is kept.
    let out = call(
        "edit",
        json!({"input": format!("{head}\nPUT >2:\n+three\n")}),
        &cx,
    )
    .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new/n.txt")).unwrap(),
        "one\r\ntwo\r\nthree\r\n"
    );
    // `edit` does not create files.
    let out = call(
        "edit",
        json!({"input": "[nope.txt#1A2B]\nPUT >$:\n+x\n"}),
        &cx,
    )
    .await;
    assert!(
        out.is_error && text(&out).contains("Use the write tool to create new files"),
        "{}",
        text(&out)
    );
}

#[tokio::test]
async fn partial_reads_guard_the_lines_they_did_not_show() {
    let dir = tempfile::tempdir().unwrap();
    let body: String = (1..=40).map(|i| format!("line {i}\n")).collect();
    std::fs::write(dir.path().join("f.txt"), body).unwrap();
    let cx = cx(dir.path());

    // A single range shows one line before and three after.
    let out = call("read", json!({"path": "f.txt:10-11"}), &cx).await;
    let head = header(&out);
    assert_eq!(
        text(&out),
        format!(
            "{head}\n9:line 9\n10:line 10\n11:line 11\n12:line 12\n13:line 13\n14:line 14\n\n\
             [26 more lines in file. Use f.txt:15 to continue]"
        )
    );
    let out = call(
        "edit",
        json!({"input": format!("{head}\nPUT 30.=30:\n+LINE 30\n")}),
        &cx,
    )
    .await;
    assert!(
        out.is_error
            && text(&out).contains("never displayed")
            && text(&out).contains("  30:line 30"),
        "{}",
        text(&out)
    );
    let out = call(
        "edit",
        json!({"input": format!("{head}\nPUT 10.=10:\n+LINE 10\n")}),
        &cx,
    )
    .await;
    assert!(!out.is_error, "{}", text(&out));
}

#[tokio::test]
async fn threads_do_not_share_seen_lines_or_registers() {
    let dir = tempfile::tempdir().unwrap();
    let body: String = (1..=40).map(|i| format!("line {i}\n")).collect();
    std::fs::write(dir.path().join("f.txt"), body).unwrap();
    // Thread ids far from the other tests': the stores are process-wide.
    let main = ToolCx {
        thread_id: 9_001,
        ..cx(dir.path())
    };
    let task = ToolCx {
        thread_id: 9_002,
        ..cx(dir.path())
    };
    let head = header(&call("read", json!({"path": "f.txt:1-3"}), &main).await);
    // The task reads the whole file: same tag, but its seen lines are its own.
    assert_eq!(
        header(&call("read", json!({"path": "f.txt"}), &task).await),
        head
    );
    let out = call("edit", json!({"input": format!("{head}\nCUT 30\n")}), &main).await;
    assert!(
        out.is_error && text(&out).contains("never displayed"),
        "{}",
        text(&out)
    );
    let out = call(
        "edit",
        json!({"input": format!("{head}\nCUT 30 @r\n")}),
        &task,
    )
    .await;
    let next = header(&out);
    // The register cut in the task is unknown to the main thread.
    let out = call(
        "edit",
        json!({"input": format!("{next}\nPUT <1 @r\n")}),
        &main,
    )
    .await;
    assert!(text(&out).contains("`@r` was empty"), "{}", text(&out));
    let out = call(
        "edit",
        json!({"input": format!("{next}\nPUT <1 @r\n")}),
        &task,
    )
    .await;
    assert!(
        !out.is_error && text(&out).contains("1:line 30"),
        "{}",
        text(&out)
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
async fn read_selectors() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("f.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("a:1.txt"), "colon\n").unwrap();
    let cx = cx(dir.path());
    let rows = |out: &ToolOutput| {
        let text = text(out);
        assert!(!out.is_error, "{text}");
        text.split_once('\n')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default()
    };

    let out = call("read", json!({"path": "f.txt:5"}), &cx).await;
    assert_eq!(rows(&out), "4:four\n5:five\n6:six");
    let out = call("read", json!({"path": "f.txt:-2"}), &cx).await;
    assert_eq!(rows(&out), "5:five\n6:six");
    let out = call("read", json!({"path": "f.txt:1+2"}), &cx).await;
    assert_eq!(
        rows(&out),
        "1:one\n2:two\n3:three\n4:four\n5:five\n\n[1 more lines in file. Use f.txt:6 to continue]"
    );
    let out = call("read", json!({"path": "f.txt:1,5-6"}), &cx).await;
    assert_eq!(rows(&out), "1:one\n…\n5:five\n6:six");
    // :raw is the text alone, exactly the lines asked for.
    let out = call("read", json!({"path": "f.txt:2-3:raw"}), &cx).await;
    assert_eq!(text(&out), "two\nthree");
    let out = call("read", json!({"path": "f.txt:raw:2"}), &cx).await;
    assert_eq!(text(&out), "two");
    // offset/limit still work for a model that sends them.
    let out = call(
        "read",
        json!({"path": "f.txt", "offset": 2, "limit": 1}),
        &cx,
    )
    .await;
    assert!(
        rows(&out).starts_with("1:one\n2:two\n3:three"),
        "{}",
        text(&out)
    );
    // A file name with a colon is read as written.
    let out = call("read", json!({"path": "a:1.txt"}), &cx).await;
    assert_eq!(rows(&out), "1:colon");

    let out = call("read", json!({"path": "f.txt:9"}), &cx).await;
    assert!(out.is_error);
    assert_eq!(
        text(&out),
        "Line 9 is beyond end of file (6 lines total). Use :1 to read from the start, or :6 to read the last line."
    );
    let out = call("read", json!({"path": "f.txt:0"}), &cx).await;
    assert!(
        out.is_error && text(&out).contains("lines are 1-indexed"),
        "{}",
        text(&out)
    );
    let out = call("read", json!({"path": "f.txt:2,9-12"}), &cx).await;
    assert_eq!(
        rows(&out),
        "2:two\n\n[Range 9-12 is beyond end of file (6 lines total); skipped]"
    );

    std::fs::write(dir.path().join("empty.txt"), "").unwrap();
    let out = call("read", json!({"path": "empty.txt"}), &cx).await;
    assert_eq!(rows(&out), "[Empty file]");
}

#[tokio::test]
async fn read_pages_stay_under_the_spill_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let body: String = (1..=3000).map(|i| format!("line number {i}\n")).collect();
    std::fs::write(dir.path().join("big.txt"), body).unwrap();
    let cx = cx(dir.path());
    let out = call("read", json!({"path": "big.txt"}), &cx).await;
    let page = text(&out);
    assert!(page.len() < 12 * 1024, "{}", page.len());
    let notice = page.lines().last().unwrap();
    let shown: usize = page.lines().filter(|l| l.contains(":line number ")).count();
    assert_eq!(
        notice,
        format!(
            "[Showing lines 1-{shown} of 3000. Use big.txt:{} to continue]",
            shown + 1
        )
    );
    // The notice's selector continues exactly where the page stopped.
    let out = call(
        "read",
        json!({"path": format!("big.txt:{}", shown + 1)}),
        &cx,
    )
    .await;
    let next = text(&out);
    assert!(
        next.lines()
            .nth(1)
            .unwrap()
            .starts_with(&format!("{shown}:line number {shown}")),
        "one line of leading context: {}",
        &next[..80]
    );
    // Lines beyond the page were not shown, so they are guarded.
    let out = call(
        "edit",
        json!({"input": format!("{}\nCUT 2990\n", header(&call("read", json!({"path": "big.txt"}), &cx).await))}),
        &cx,
    )
    .await;
    assert!(
        out.is_error && text(&out).contains("never displayed"),
        "{}",
        text(&out)
    );
}

#[tokio::test]
async fn read_cuts_wide_lines_and_refuses_edits_until_a_raw_read() {
    let dir = tempfile::tempdir().unwrap();
    let wide = "w".repeat(600);
    std::fs::write(dir.path().join("min.js"), format!("short\n{wide}\n")).unwrap();
    let cx = cx(dir.path());
    let out = call("read", json!({"path": "min.js"}), &cx).await;
    let head = header(&out);
    assert_eq!(
        text(&out),
        format!("{head}\n1:short\n2:{}…", "w".repeat(512))
    );
    let patch = json!({"input": format!("{head}\nPUT 2.=2:\n+narrow\n")});
    let out = call("edit", patch.clone(), &cx).await;
    assert!(
        out.is_error && text(&out).contains("Read `min.js:2:raw` for their full content"),
        "{}",
        text(&out)
    );
    let out = call("read", json!({"path": "min.js:2:raw"}), &cx).await;
    assert_eq!(text(&out), wide);
    let out = call("edit", patch, &cx).await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("min.js")).unwrap(),
        "short\nnarrow\n"
    );
}

#[tokio::test]
async fn read_shows_crlf_bom_and_non_utf8_files() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("win.txt"), "\u{feff}one\r\ntwo\r\n").unwrap();
    std::fs::write(
        dir.path().join("sjis.txt"),
        [0x82, 0xa0, b'\n', b'a', b'\n'],
    )
    .unwrap();
    let cx = cx(dir.path());
    let out = call("read", json!({"path": "win.txt"}), &cx).await;
    let head = header(&out);
    assert_eq!(text(&out), format!("{head}\n1:one\n2:two"));
    let out = call(
        "edit",
        json!({"input": format!("{head}\nPUT 1.=1:\n+ONE\n")}),
        &cx,
    )
    .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read(dir.path().join("win.txt")).unwrap(),
        "\u{feff}ONE\r\ntwo\r\n".as_bytes()
    );

    // No tag for a file `edit` would refuse.
    let out = call("read", json!({"path": "sjis.txt"}), &cx).await;
    let shown = text(&out);
    assert!(
        !out.is_error
            && shown.starts_with(
                "1:\u{fffd}\u{fffd}\n2:a\n\n[Not valid UTF-8 (first invalid byte at 0)"
            ),
        "{shown}"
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
        .call(json!({"path": format!("{mine_file}:2:raw")}), &cx)
        .await;
    assert_eq!(text(&out), "beta");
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
            json!({"input": format!("[{mine_file}#1A2B]\nPUT 1.=1:\n+x\n")}),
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
