use serde_json::json;
use tokio_util::sync::CancellationToken;

use super::*;

fn cx(dir: &Path) -> ToolCx {
    ToolCx {
        thread_id: 1,
        cwd: dir.to_path_buf(),
        cancel: CancellationToken::new(),
        spill_dir: None,
        model: None,
        writable: Vec::new(),
    }
}

fn tool(name: &str) -> Arc<dyn Tool> {
    match name {
        "read" => Arc::new(fs::Read),
        "write" => Arc::new(fs::Write),
        "edit" => Arc::new(fs::Edit),
        "bash" => Arc::new(shell::Bash),
        "grep" => Arc::new(search::Grep::default()),
        "glob" => Arc::new(search::Glob),
        _ => unreachable!("{name}"),
    }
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
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("hosts"), "x").unwrap();
    if !ioti_platform::fs::symlinks_allowed(dir.path()) {
        return;
    }
    ioti_platform::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
    let out = tool("write")
        .call(json!({"path": "link/hosts", "content": "y"}), &cx)
        .await;
    assert!(
        out.is_error && text(&out).contains("outside"),
        "{}",
        text(&out)
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("hosts")).unwrap(),
        "x"
    );
}

/// `read`, `grep` and `glob` read outside the working directory (as `bash` can), showing those files without a
/// tag; `write` and `edit` still refuse them.
#[tokio::test]
async fn read_tools_reach_outside_cwd_and_writes_do_not() {
    let dir = tempfile::tempdir().unwrap();
    let (work, repo) = (dir.path().join("work"), dir.path().join("repo"));
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/lib.rs"), "fn needle() {}\nfn other() {}\n").unwrap();
    let cx = cx(&work);
    let real = ioti_platform::fs::canonicalize(&repo).unwrap();
    let lib = real.join("src").join("lib.rs");
    let shown = lib.display().to_string();

    for path in [
        repo.join("src/lib.rs").display().to_string(),
        "../repo/src/lib.rs".into(),
    ] {
        let out = tool("read").call(json!({"path": path}), &cx).await;
        assert_eq!(
            text(&out),
            format!("[{shown}]\n1|fn needle() {{}}\n2|fn other() {{}}"),
            "{path}"
        );
    }
    let out = tool("read")
        .call(
            json!({"path": format!("{}:2:raw", repo.join("src/lib.rs").display())}),
            &cx,
        )
        .await;
    assert_eq!(text(&out), "fn other() {}");
    let out = tool("read")
        .call(json!({"path": repo.display().to_string()}), &cx)
        .await;
    assert!(
        !out.is_error && text(&out).contains("src/"),
        "{}",
        text(&out)
    );

    let out = tool("grep")
        .call(
            json!({"pattern": "needle", "path": repo.display().to_string(), "glob": "src/*.rs"}),
            &cx,
        )
        .await;
    assert!(
        text(&out).starts_with(&format!("[{shown}]\n*1|fn needle() {{}}")),
        "{}",
        text(&out)
    );
    let out = tool("glob")
        .call(
            json!({"pattern": "src/*.rs", "path": repo.display().to_string()}),
            &cx,
        )
        .await;
    assert_eq!(text(&out), shown);

    let out = tool("write")
        .call(json!({"path": shown, "content": "x"}), &cx)
        .await;
    assert!(
        out.is_error && text(&out).contains("outside the working directory"),
        "{}",
        text(&out)
    );
    let out = tool("edit")
        .call(
            json!({"input": format!("[{shown}#1A2B]\nPUT 1.=1:\n+x\n")}),
            &cx,
        )
        .await;
    assert!(
        out.is_error && text(&out).contains("outside the working directory"),
        "{}",
        text(&out)
    );
    assert_eq!(
        std::fs::read_to_string(&lib).unwrap(),
        "fn needle() {}\nfn other() {}\n"
    );
}

#[tokio::test]
async fn read_selectors() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("f.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\n",
    )
    .unwrap();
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
    // A file name with a colon is read as written (where a name may have one: Windows refuses it).
    if std::fs::write(dir.path().join("a:1.txt"), "colon\n").is_ok() {
        let out = call("read", json!({"path": "a:1.txt"}), &cx).await;
        assert_eq!(rows(&out), "1:colon");
    }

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
                "[sjis.txt]\n1|\u{fffd}\u{fffd}\n2|a\n\n[Not valid UTF-8 (first invalid byte at 0)"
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
    let head = header(&out);
    assert!(head.starts_with("[src/a.rs#"), "{head}");
    assert_eq!(text(&out), format!("{head}\n*2:fn needle() {{}}"));
    let out = tool("glob").call(json!({"pattern": "**/*.rs"}), &cx).await;
    assert_eq!(text(&out), "src/a.rs");
    let out = tool("grep").call(json!({"pattern": "("}), &cx).await;
    assert!(out.is_error && text(&out).contains("Invalid regex"));
}

/// The `[PATH#TAG]` / `[PATH]` section headers of a `grep` reply, in order.
fn sections(out: &ToolOutput) -> Vec<String> {
    let text = text(out);
    assert!(!out.is_error, "{text}");
    text.lines()
        .filter(|l| l.starts_with('[') && l.ends_with(']') && !l.contains(' '))
        .map(str::to_owned)
        .collect()
}

async fn edit_with(head: &str, ops: &str, cx: &ToolCx) -> ToolOutput {
    call("edit", json!({"input": format!("{head}\n{ops}\n")}), cx).await
}

#[tokio::test]
async fn grep_tags_its_hits_for_edit_without_a_read() {
    let dir = tempfile::tempdir().unwrap();
    let a = "fn a() {}\nlet x = 1;\nlet y = 2;\nfn needle() {}\nlet z = 3;\n";
    std::fs::write(dir.path().join("a.rs"), a).unwrap();
    std::fs::write(dir.path().join("b.rs"), "// needle\nkeep\n").unwrap();
    let cx = cx(dir.path());

    let out = call("grep", json!({"pattern": "needle"}), &cx).await;
    let heads = sections(&out);
    assert_eq!(heads.len(), 2, "{}", text(&out));
    let (ha, hb) = (&heads[0], &heads[1]);
    // The tag is the whole file's, as `read` computes it.
    assert_eq!(*ha, format!("[a.rs#{}]", hashline::file_hash(a)));
    assert_eq!(
        text(&out),
        format!("{ha}\n*4:fn needle() {{}}\n\n{hb}\n*1:// needle")
    );

    // A hit line is editable straight from the grep reply.
    let out = edit_with(ha, "PUT 4.=4:\n+fn found() {}", &cx).await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.rs")).unwrap(),
        "fn a() {}\nlet x = 1;\nlet y = 2;\nfn found() {}\nlet z = 3;\n"
    );
    // A line the grep did not show is not.
    let out = edit_with(hb, "PUT 2.=2:\n+changed", &cx).await;
    assert!(
        out.is_error && text(&out).contains("never displayed"),
        "{}",
        text(&out)
    );
    // A file changed after the grep makes its tag stale.
    std::fs::write(
        dir.path().join("b.rs"),
        "// needle (edited elsewhere)\nkeep\n",
    )
    .unwrap();
    let out = edit_with(hb, "PUT 1.=1:\n+// mine", &cx).await;
    assert!(
        out.is_error && text(&out).contains("file changed between read and edit"),
        "{}",
        text(&out)
    );
}

#[tokio::test]
async fn grep_context_rows_are_seen_and_gaps_are_not() {
    let dir = tempfile::tempdir().unwrap();
    let body: String = (1..=10)
        .map(|i| match i {
            3 | 5 | 9 => format!("hit {i}\n"),
            _ => format!("line {i}\n"),
        })
        .collect();
    std::fs::write(dir.path().join("f.txt"), body).unwrap();
    let cx = cx(dir.path());
    let grep = search::Grep {
        context_before: 1,
        context_after: 1,
    };

    let out = grep.call(json!({"pattern": "^hit"}), &cx).await;
    let head = header(&out);
    assert_eq!(
        text(&out),
        format!(
            "{head}\n 2:line 2\n*3:hit 3\n 4:line 4\n*5:hit 5\n 6:line 6\n...\n 8:line 8\n*9:hit 9\n 10:line 10"
        )
    );
    let out = edit_with(&head, "PUT 7.=7:\n+LINE 7", &cx).await;
    assert!(
        out.is_error && text(&out).contains("never displayed"),
        "{}",
        text(&out)
    );
    let out = edit_with(&head, "PUT 2.=2:\n+LINE 2\nPUT 10.=10:\n+LINE 10", &cx).await;
    assert!(!out.is_error, "{}", text(&out));
}

#[tokio::test]
async fn grep_tags_like_read_and_leaves_non_utf8_untagged() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a_win.txt"), "\u{feff}one\r\nneedle\r\n").unwrap();
    std::fs::write(
        dir.path().join("b_sjis.txt"),
        [0x82, 0xa0, b'\n', b'n', b'e', b'e', b'd', b'l', b'e', b'\n'],
    )
    .unwrap();
    let cx = cx(dir.path());

    let out = call("grep", json!({"pattern": "needle"}), &cx).await;
    let heads = sections(&out);
    // BOM and CRLF are normalized before hashing, exactly as `read` does.
    assert_eq!(
        heads[0],
        format!("[a_win.txt#{}]", hashline::file_hash("one\nneedle\n"))
    );
    assert_eq!(
        text(&out),
        format!(
            "{}\n*2:needle\n\n[b_sjis.txt]\n*2|needle\n\n\
             [Sections headed `[PATH]` without a tag (`LINE|TEXT` rows) cannot be edited with `edit`.]",
            heads[0]
        )
    );
    let out = edit_with(&heads[0], "PUT 2.=2:\n+found", &cx).await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read(dir.path().join("a_win.txt")).unwrap(),
        "\u{feff}one\r\nfound\r\n".as_bytes()
    );
}

#[tokio::test]
async fn grep_stays_under_the_spill_threshold_and_records_only_what_it_shows() {
    let dir = tempfile::tempdir().unwrap();
    let row = "x".repeat(100);
    for f in 0..30 {
        let body: String = (1..=10).map(|i| format!("needle {i} {row}\n")).collect();
        std::fs::write(dir.path().join(format!("f{f:02}.txt")), body).unwrap();
    }
    let cx = cx(dir.path());

    let out = call("grep", json!({"pattern": "needle"}), &cx).await;
    let shown = text(&out);
    assert!(shown.len() < 12 * 1024, "{}", shown.len());
    let note = shown.lines().last().unwrap();
    assert!(
        note.starts_with("[Output stopped at 10 KB inside [f"),
        "{note}"
    );
    // The section the budget cut: its last shown row is seen, the next one is not.
    let cut_head = note
        .split(" inside ")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .unwrap()
        .to_owned();
    let section = shown.split(&format!("{cut_head}\n")).nth(1).unwrap();
    let last: u32 = section
        .lines()
        .take_while(|l| l.starts_with('*'))
        .last()
        .map(|l| l[1..l.find(':').unwrap()].parse().unwrap())
        .unwrap();
    assert!(last < 10, "{section}");
    let out = edit_with(
        &cut_head,
        &format!("PUT {}.={}:\n+y", last + 1, last + 1),
        &cx,
    )
    .await;
    assert!(
        out.is_error && text(&out).contains("never displayed"),
        "{}",
        text(&out)
    );
    let out = edit_with(&cut_head, &format!("PUT {last}.={last}:\n+y"), &cx).await;
    assert!(!out.is_error, "{}", text(&out));
}

#[tokio::test]
async fn grep_caps_matches_per_file() {
    let dir = tempfile::tempdir().unwrap();
    let hot: String = (1..=60).map(|i| format!("needle {i}\n")).collect();
    std::fs::write(dir.path().join("a_hot.txt"), &hot).unwrap();
    std::fs::write(dir.path().join("b_cold.txt"), "needle cold\n").unwrap();
    let cx = cx(dir.path());

    // A directory search keeps 10 hits per file, so the file after the hot one still shows.
    let out = call("grep", json!({"pattern": "needle"}), &cx).await;
    let shown = text(&out);
    assert!(shown.contains("*10:needle 10\n"), "{shown}");
    assert!(!shown.contains("*11:"), "{shown}");
    assert!(shown.contains("*1:needle cold"), "{shown}");
    assert!(
        shown.contains("[More than 10 matches in a_hot.txt; grep keeps the first 10 per file"),
        "{shown}"
    );
    let head = shown.lines().next().unwrap().to_owned();
    let out = edit_with(&head, "PUT 11.=11:\n+y", &cx).await;
    assert!(
        out.is_error && text(&out).contains("never displayed"),
        "{}",
        text(&out)
    );

    // One file alone keeps 50.
    let out = call(
        "grep",
        json!({"pattern": "needle", "path": "a_hot.txt"}),
        &cx,
    )
    .await;
    let shown = text(&out);
    assert!(shown.contains("*50:needle 50\n"), "{shown}");
    assert!(!shown.contains("*51:"), "{shown}");
    assert!(
        shown.contains("[More than 50 matches; grep keeps the first 50 in a file."),
        "{shown}"
    );

    // Exactly at the cap is complete: no notice.
    let out = call(
        "grep",
        json!({"pattern": "^needle ([1-9]|10)$", "path": "."}),
        &cx,
    )
    .await;
    assert!(!text(&out).contains("More than"), "{}", text(&out));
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
    assert!(text(&out).ends_with("Output before the kill:\n(no output)"));
    assert!(started.elapsed().as_secs() < 10);
}

/// A timed-out command gives what it wrote before the kill, also when a process it left in the background holds
/// its pipes.
#[tokio::test]
async fn bash_gives_the_output_of_a_timed_out_command() {
    let dir = tempfile::tempdir().unwrap();
    let cx = cx(dir.path());
    let started = std::time::Instant::now();
    let out = tool("bash")
        .call(
            json!({"command": "echo before; echo oops >&2; sleep 30 & sleep 30", "timeout": 1}),
            &cx,
        )
        .await;
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    assert!(out.is_error);
    let shown = text(&out);
    assert!(
        shown.starts_with("Command timed out after 1s and was killed. Pass a larger `timeout`"),
        "{shown}"
    );
    assert!(
        shown.ends_with("Output before the kill:\nbefore\n[stderr]\noops\n"),
        "{shown}"
    );
}

/// A process that left the command's tree (`setsid`) and holds its pipes does not keep the result back.
#[cfg(unix)]
#[tokio::test]
async fn bash_returns_soon_when_an_escaped_process_holds_the_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let cx = cx(dir.path());
    let started = std::time::Instant::now();
    let out = tool("bash")
        .call(
            json!({"command": "echo before; perl -e 'use POSIX; POSIX::setsid(); sleep 6' & sleep 30", "timeout": 1}),
            &cx,
        )
        .await;
    assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
    assert!(out.is_error);
    let shown = text(&out);
    assert!(shown.contains("timed out"), "{shown}");
    assert!(
        shown.ends_with("Output before the kill:\n(the output could not be collected)"),
        "{shown}"
    );
}

/// A command's tree stays in the set `shell::kill_all` ends while what it left in the background runs. The set is
/// shared by every test here, so this one ends its own tree instead.
#[cfg(unix)]
#[tokio::test]
async fn bash_keeps_a_tree_that_left_a_process_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let cx = cx(dir.path());
    let out = tool("bash")
        .call(
            json!({"command": "nohup sleep 30 >/dev/null 2>&1 & echo $$"}),
            &cx,
        )
        .await;
    assert!(!out.is_error, "{}", text(&out));
    let id: u32 = text(&out).trim().parse().unwrap();
    assert!(shell::live_trees().contains(&id));
    let out = tool("bash")
        .call(json!({"command": format!("kill -KILL -- -{id}")}), &cx)
        .await;
    assert!(!out.is_error, "{}", text(&out));
    let started = std::time::Instant::now();
    while shell::live_trees().contains(&id) {
        assert!(started.elapsed().as_secs() < 10, "lived on");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[test]
fn descriptions_are_short() {
    let dir = tempfile::tempdir().unwrap();
    let core = crate::Core::open_in_memory(
        dir.path().to_path_buf(),
        Arc::new(ioti_router::ScriptedLlm::default()),
        Arc::new(ioti_router::Catalog::from_models(vec![])),
    )
    .unwrap();
    for t in crate::agent::testutil::thread_tools(&core, 1) {
        assert!(t.def().description.len() < 4_000);
    }
    assert!(image::schema().to_string().len() + image::DESCRIPTION.len() < 4_000);
    assert_eq!(names().len(), 9);
}

/// The read tools take `~/` for the home directory.
#[test]
fn read_paths_expand_the_home_directory() {
    let dir = tempfile::tempdir().unwrap();
    let Some(home) = ioti_platform::dirs::home() else {
        return;
    };
    let home = ioti_platform::fs::canonicalize(&home).unwrap();
    let cx = cx(dir.path());
    assert_eq!(super::resolve_readable(&cx, "~"), home);
    assert_eq!(
        super::resolve_readable(&cx, "~/no-such-file"),
        home.join("no-such-file")
    );
}

/// The spilled outputs are read like any file outside the working directory: without a tag, and `write` and
/// `edit` refuse them.
#[tokio::test]
async fn spilled_outputs_are_read_without_a_tag_and_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let (work, mine) = (dir.path().join("work"), dir.path().join("spill/1"));
    for d in [&work, &mine] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(mine.join("c1.txt"), "alpha\nbeta\n").unwrap();
    let cx = ToolCx {
        spill_dir: Some(mine.clone()),
        ..cx(&work)
    };
    let mine_file = mine.join("c1.txt").display().to_string();

    let out = tool("read")
        .call(json!({"path": format!("{mine_file}:2:raw")}), &cx)
        .await;
    assert_eq!(text(&out), "beta");
    let out = tool("read").call(json!({"path": mine_file}), &cx).await;
    assert!(
        text(&out).ends_with("c1.txt]\n1|alpha\n2|beta"),
        "{}",
        text(&out)
    );
    let out = tool("grep")
        .call(json!({"pattern": "alp", "path": mine_file}), &cx)
        .await;
    // Outside the working directory, by its whole path as the system writes it.
    let shown = Path::new("spill").join("1").join("c1.txt");
    assert!(
        text(&out).ends_with(&format!(
            "{}]\n*1|alpha\n\n\
             [Sections headed `[PATH]` without a tag (`LINE|TEXT` rows) cannot be edited with `edit`.]",
            shown.display()
        )),
        "{}",
        text(&out)
    );
    for (name, args) in [
        ("write", json!({"path": mine_file, "content": "x"})),
        (
            "edit",
            json!({"input": format!("[{mine_file}#1A2B]\nPUT 1.=1:\n+x\n")}),
        ),
    ] {
        let out = tool(name).call(args, &cx).await;
        assert!(
            out.is_error && text(&out).contains("outside the working directory"),
            "{name}: {}",
            text(&out)
        );
    }
    assert_eq!(
        std::fs::read_to_string(mine.join("c1.txt")).unwrap(),
        "alpha\nbeta\n"
    );
}

/// The selectable names are registered, and every registered tool is named as it is registered, in a channel and
/// outside one.
#[tokio::test]
async fn selectable_names_are_registered() {
    let dir = tempfile::tempdir().unwrap();
    let core = crate::Core::open_in_memory(
        dir.path().to_path_buf(),
        Arc::new(ioti_router::ScriptedLlm::default()),
        Arc::new(ioti_router::Catalog::from_models(vec![])),
    )
    .unwrap();
    let channel = crate::thread::Channel {
        platform: "discord".into(),
        address: "1/c".into(),
        label: "#general".into(),
    };
    let turn = |channel| Turn {
        thread_id: 1,
        channel,
        speakers: &[],
    };
    let registered = core.tools.names(&core, &turn(None)).await;
    assert!(super::names().iter().all(|n| registered.contains(n)));
    assert!(super::names().contains(&"image_generate".to_string()));
    for t in [turn(None), turn(Some(&channel))] {
        for name in &registered {
            assert_eq!(&core.tools.make(name, &core, &t).unwrap().def().name, name);
        }
        let made: Vec<String> = core
            .tools
            .for_turn(&core, &t, &super::lists::Allowed::default())
            .iter()
            .map(|t| t.def().name)
            .collect();
        assert_eq!(made, registered);
    }
}

/// A host's tool of the same name replaces the registered one; `allowed` narrows the tools to those it names.
#[test]
fn a_registered_tool_replaces_one_of_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    let core = crate::Core::open_in_memory(
        dir.path().to_path_buf(),
        Arc::new(ioti_router::ScriptedLlm::default()),
        Arc::new(ioti_router::Catalog::from_models(vec![])),
    )
    .unwrap();
    let turn = Turn {
        thread_id: 1,
        channel: None,
        speakers: &[],
    };
    core.tools
        .register("read", Arc::new(|_: &Arc<crate::Core>, _: &Turn<'_>| None));
    assert!(core.tools.make("read", &core, &turn).is_none());
    let allowed = super::lists::Allowed(Some(["read", "grep", "nope"].map(String::from).into()));
    let made: Vec<String> = core
        .tools
        .for_turn(&core, &turn, &allowed)
        .iter()
        .map(|t| t.def().name)
        .collect();
    assert_eq!(made, ["grep"]);
}

/// A list naming the old memory tools (`memory_search`, ..) or actions gives the `memory` group with those actions;
/// one naming the group gives all of them, and the base tools stay single tools.
#[tokio::test]
async fn a_list_of_member_names_narrows_a_group() {
    let dir = tempfile::tempdir().unwrap();
    let core = crate::Core::open_in_memory(
        dir.path().to_path_buf(),
        Arc::new(ioti_router::ScriptedLlm::default()),
        Arc::new(ioti_router::Catalog::from_models(vec![])),
    )
    .unwrap();
    let turn = Turn {
        thread_id: 1,
        channel: None,
        speakers: &[],
    };
    let actions = async |names: &[&str]| {
        let allowed = super::lists::Allowed(Some(names.iter().map(|n| n.to_string()).collect()));
        let tools = core.tools.for_turn(&core, &turn, &allowed);
        let mut found = Vec::new();
        for t in tools {
            let name = t.def().name;
            if ["memory", "routine", "schedule"].contains(&name.as_str()) {
                let out = t.call(serde_json::json!({}), &cx(dir.path())).await;
                let defs: Vec<serde_json::Value> = serde_json::from_str(&text(&out)).unwrap();
                found.extend(
                    defs.iter()
                        .map(|d| format!("{name}.{}", d["action"].as_str().unwrap())),
                );
            } else {
                found.push(name);
            }
        }
        found
    };
    assert_eq!(
        actions(&["memory_search", "memory_get", "read"]).await,
        ["memory.search", "memory.get", "read"]
    );
    assert_eq!(
        actions(&["update"]).await,
        ["memory.update", "routine.update"]
    );
    assert_eq!(actions(&["memory"]).await.len(), 5);
    assert_eq!(actions(&["routine"]).await.len(), 5);
    assert_eq!(actions(&["schedule"]).await.len(), 3);
    assert_eq!(
        actions(&["schedule_cancel", "list"]).await,
        ["routine.list", "schedule.list", "schedule.cancel"]
    );
    let base = [
        "bash",
        "conversation_search",
        "edit",
        "glob",
        "grep",
        "image_generate",
        "read",
        "skill",
        "web_fetch",
        "web_search",
        "write",
    ];
    assert_eq!(actions(&base).await, base);
}

/// A core whose catalog has the chat test model and one image model, and the model roles with `image_role`.
fn image_setup(
    dir: &Path,
    image_role: Option<&str>,
) -> (
    Arc<crate::Core>,
    Arc<ioti_router::ScriptedLlm>,
    crate::roles::Roles,
) {
    use crate::agent::testutil::model;
    let image = ioti_router::Model {
        provider: "openai".into(),
        id: "gpt-image-2.5-flare".into(),
        kind: Some("image".into()),
        ..model(200_000)
    };
    let llm = Arc::new(ioti_router::ScriptedLlm::default());
    let core = crate::Core::open_in_memory(
        dir.to_path_buf(),
        llm.clone(),
        Arc::new(ioti_router::Catalog::from_models(vec![
            model(200_000),
            image,
        ])),
    )
    .unwrap();
    core.add_image_root(dir.join("tool-outputs"));
    core.add_image_root(dir.join("bots"));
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
    (core, llm, roles)
}

#[tokio::test]
async fn image_generate_saves_files_and_records_stats() {
    let dir = tempfile::tempdir().unwrap();
    let (core, llm, roles) = image_setup(dir.path(), Some("openai/gpt-image-2.5-flare"));
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut c = cx(&work);
    c.spill_dir = Some(dir.path().join("tool-outputs/1"));
    let t = image::ImageGenerate {
        core: core.clone(),
        scope: None,
        roles: Box::new(move |_| Ok(roles.clone())),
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
        assert_eq!(
            std::fs::read(p).unwrap(),
            ioti_router::scripted::SCRIPTED_IMAGE
        );
    }
    assert_eq!(Path::new(paths[0]).parent(), c.spill_dir.as_deref());
    assert!(Path::new(paths[2]).parent().unwrap().ends_with("work/art"));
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
    let (core, llm, roles) = image_setup(dir.path(), None);
    let t = image::ImageGenerate {
        core,
        scope: None,
        roles: Box::new(move |_| Ok(roles.clone())),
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

#[tokio::test]
async fn soul_md_in_the_data_dir_is_writable_and_editable_from_a_bot_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("bots/1");
    std::fs::create_dir_all(&work).unwrap();
    let mut c = cx(&work);
    c.spill_dir = Some(dir.path().join("tool-outputs/1"));
    let out = tool("write")
        .call(json!({"path": "../../SOUL.md", "content": "a\nb\n"}), &c)
        .await;
    assert!(!out.is_error, "{}", text(&out));
    let file = dir.path().join("SOUL.md");
    let tag = crate::tools::hashline::file_hash(&std::fs::read_to_string(&file).unwrap());
    let out = tool("edit")
        .call(
            json!({"input": format!("[{}#{tag}]\nPUT 2.=2:\n+c\n", file.display())}),
            &c,
        )
        .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nc\n");
    // Only that file: its neighbours stay outside.
    for path in ["../../SOUL.md.bak", "../../OTHER.md"] {
        let out = tool("write")
            .call(json!({"path": path, "content": "x"}), &c)
            .await;
        assert!(out.is_error, "{path}: {}", text(&out));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_soul_md_symlink_in_the_data_dir_cannot_escape_it() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("bots/1");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(dir.path().join("config.json"), "{}").unwrap();
    std::os::unix::fs::symlink(dir.path().join("config.json"), dir.path().join("SOUL.md")).unwrap();
    let mut c = cx(&work);
    c.spill_dir = Some(dir.path().join("tool-outputs/1"));
    let out = tool("write")
        .call(json!({"path": "../../SOUL.md", "content": "x"}), &c)
        .await;
    assert!(out.is_error, "{}", text(&out));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("config.json")).unwrap(),
        "{}"
    );
}

#[tokio::test]
async fn the_shared_skills_are_writable_and_editable_from_a_bot_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("bots/1");
    std::fs::create_dir_all(&work).unwrap();
    let mut c = cx(&work);
    c.spill_dir = Some(dir.path().join("tool-outputs/1"));
    let skill = "../../skills/tea/SKILL.md";
    let out = tool("write")
        .call(json!({"path": skill, "content": "a\nb\n"}), &c)
        .await;
    assert!(!out.is_error, "{}", text(&out));
    let file = dir.path().join("skills/tea/SKILL.md");
    let tag = crate::tools::hashline::file_hash(&std::fs::read_to_string(&file).unwrap());
    let out = tool("edit")
        .call(
            json!({"input": format!("[{}#{tag}]\nPUT 2.=2:\n+c\n", file.display())}),
            &c,
        )
        .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nc\n");
    // The bundled skills next to it stay outside.
    let out = tool("write")
        .call(
            json!({"path": "../../skills-bundled/tea/SKILL.md", "content": "x"}),
            &c,
        )
        .await;
    assert!(out.is_error, "{}", text(&out));
}

#[tokio::test]
async fn the_mcp_scripts_are_writable_and_editable_from_a_bot_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("bots/1");
    std::fs::create_dir_all(&work).unwrap();
    let mut c = cx(&work);
    c.spill_dir = Some(dir.path().join("tool-outputs/1"));
    let out = tool("write")
        .call(json!({"path": "../../mcp/srv.py", "content": "a\nb\n"}), &c)
        .await;
    assert!(!out.is_error, "{}", text(&out));
    let file = dir.path().join("mcp/srv.py");
    let tag = crate::tools::hashline::file_hash(&std::fs::read_to_string(&file).unwrap());
    let out = tool("edit")
        .call(
            json!({"input": format!("[{}#{tag}]\nPUT 2.=2:\n+c\n", file.display())}),
            &c,
        )
        .await;
    assert!(!out.is_error, "{}", text(&out));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nc\n");
    // The rest of the data dir stays outside.
    let out = tool("write")
        .call(json!({"path": "../../config.json", "content": "x"}), &c)
        .await;
    assert!(out.is_error, "{}", text(&out));
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_in_the_mcp_dir_cannot_escape_it() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("bots/1");
    let mcp = dir.path().join("mcp");
    for d in [&work, &mcp] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(dir.path().join("config.json"), "{}").unwrap();
    std::os::unix::fs::symlink(dir.path().join("config.json"), mcp.join("link.json")).unwrap();
    std::os::unix::fs::symlink(dir.path(), mcp.join("up")).unwrap();
    let mut c = cx(&work);
    c.spill_dir = Some(dir.path().join("tool-outputs/1"));
    for path in ["../../mcp/link.json", "../../mcp/up/config.json"] {
        let out = tool("write")
            .call(json!({"path": path, "content": "x"}), &c)
            .await;
        assert!(out.is_error, "{path}: {}", text(&out));
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("config.json")).unwrap(),
        "{}"
    );
}

#[test]
fn claude_skills_in_home_are_a_skill_dir() {
    let dirs = super::skill_dirs(Path::new("/d"), Some(Path::new("/h")));
    assert_eq!(
        dirs,
        [
            PathBuf::from("/d/skills"),
            PathBuf::from("/h/.claude/skills")
        ]
    );
}

#[tokio::test]
async fn the_transcript_reads_images_of_configured_roots_only() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _llm, _bot) = image_setup(dir.path(), None);
    let img = ioti_router::scripted::SCRIPTED_IMAGE;
    for d in ["tool-outputs/1", "bots/1", "elsewhere"] {
        std::fs::create_dir_all(dir.path().join(d)).unwrap();
        std::fs::write(dir.path().join(d).join("a.png"), img).unwrap();
    }
    std::fs::write(dir.path().join("bots/1/a.txt"), "text").unwrap();
    let at = |p: &str| dir.path().join(p).display().to_string();
    assert_eq!(
        image::read_output(&core, &at("tool-outputs/1/a.png")).unwrap(),
        img
    );
    assert_eq!(
        image::read_output(&core, &format!("file://{}", at("bots/1/a.png"))).unwrap(),
        img
    );
    assert!(image::read_output(&core, &at("elsewhere/a.png")).is_err());
    core.add_image_root(dir.path().join("elsewhere"));
    assert_eq!(
        image::read_output(&core, &at("elsewhere/a.png")).unwrap(),
        img
    );
    core.set_image_roots(vec![dir.path().join("elsewhere")]);
    assert!(image::read_output(&core, &at("tool-outputs/1/a.png")).is_err());
    assert!(image::read_output(&core, &at("elsewhere/a.png")).is_ok());
    assert!(image::read_output(&core, &at("bots/1/a.txt")).is_err());
}
