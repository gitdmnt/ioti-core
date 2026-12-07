//! End-to-end behavior of `edit` against real files: what omp's `hashline_apply`,
//! `hashline_patcher` and `session` tests cover, for the parts that were ported.

use std::path::PathBuf;

use super::*;

struct Ctx {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: EditStore,
}

impl Ctx {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = ioti_platform::fs::canonicalize(dir.path()).unwrap();
        Self {
            _dir: dir,
            root,
            store: EditStore::new(),
        }
    }

    /// A context with `name` holding `let v0001 = 1;` .. for `lines` lines.
    fn numbered(name: &str, lines: usize) -> Self {
        let ctx = Self::new();
        let text: String = (1..=lines)
            .map(|i| format!("let v{i:04} = {i};\n"))
            .collect();
        ctx.write(name, &text);
        ctx
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn text(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap()
    }

    /// What `read` does: snapshot the file and mark `seen` lines as displayed.
    fn read_lines(&self, name: &str, seen: &[u32]) -> String {
        let file = FileText::decode(&std::fs::read(self.path(name)).unwrap()).unwrap();
        self.store.record(&self.path(name), &file.text, Some(seen))
    }

    fn read(&self, name: &str) -> String {
        let count = self.text(name).lines().count() as u32;
        self.read_lines(name, &(1..=count).collect::<Vec<_>>())
    }

    fn edit(&self, patch: &str) -> Result<String, String> {
        self.edit_in(&self.store, patch)
    }

    /// `edit` with another conversation's store (a task beside the main thread).
    fn edit_in(&self, store: &EditStore, patch: &str) -> Result<String, String> {
        let root = self.root.clone();
        let resolve = move |path: &str| -> Result<PathBuf, String> {
            let joined = root.join(path);
            let mut out = PathBuf::new();
            for part in joined.components() {
                match part {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        out.pop();
                    }
                    other => out.push(other),
                }
            }
            if out.starts_with(&root) {
                Ok(out)
            } else {
                Err(format!("`{path}` is outside the working directory"))
            }
        };
        edit(
            patch,
            &Fs {
                cwd: &self.root,
                resolve: &resolve,
            },
            store,
        )
    }

    fn head_tag(&self, name: &str) -> String {
        file_hash(&FileText::new(&self.text(name)).text)
    }
}

#[test]
fn replace_insert_and_delete_reply_with_the_new_header_and_region() {
    let ctx = Ctx::new();
    ctx.write("a.txt", "one\ntwo\nthree\nfour\nfive\nsix\nseven\n");
    let tag = ctx.read("a.txt");
    let reply = ctx
        .edit(&format!("[a.txt#{tag}]\nPUT 4.=4:\n+FOUR\n+4.5\n"))
        .unwrap();
    assert_eq!(
        ctx.text("a.txt"),
        "one\ntwo\nthree\nFOUR\n4.5\nfive\nsix\nseven\n"
    );
    let new_tag = ctx.head_tag("a.txt");
    assert_ne!(tag, new_tag);
    assert_eq!(
        reply,
        format!("[a.txt#{new_tag}]\n2:two\n3:three\n4:FOUR\n5:4.5\n6:five\n7:six")
    );

    // The reply's header and numbers are enough for the next edit.
    let reply = ctx
        .edit(&format!("[a.txt#{new_tag}]\nPUT >5:\n+inserted\nCUT 2\n"))
        .unwrap();
    assert_eq!(
        ctx.text("a.txt"),
        "one\nthree\nFOUR\n4.5\ninserted\nfive\nsix\nseven\n"
    );
    assert!(
        reply.starts_with(&format!(
            "[a.txt#{}]\n1:one\n2:three",
            ctx.head_tag("a.txt")
        )),
        "{reply}"
    );
    assert!(reply.contains("5:inserted"), "{reply}");
}

#[test]
fn several_hunks_use_original_numbers_and_several_files_fit_one_call() {
    let ctx = Ctx::numbered("a.rs", 12);
    ctx.write("docs/b.md", "# Title\n\n- one\n");
    let (a, b) = (ctx.read("a.rs"), ctx.read("docs/b.md"));
    let reply = ctx
        .edit(&format!(
            "*** Begin Patch\n[a.rs#{a}]\nPUT 2.=3:\n+let merged = 5;\nPUT <10:\n+// before ten\nCUT 12\nPUT <1:\n+// head\n[docs/b.md#{b}]\nPUT >3:\n+- two\n*** End Patch\n"
        ))
        .unwrap();
    assert_eq!(
        ctx.text("a.rs").lines().collect::<Vec<_>>(),
        [
            "// head",
            "let v0001 = 1;",
            "let merged = 5;",
            "let v0004 = 4;",
            "let v0005 = 5;",
            "let v0006 = 6;",
            "let v0007 = 7;",
            "let v0008 = 8;",
            "let v0009 = 9;",
            "// before ten",
            "let v0010 = 10;",
            "let v0011 = 11;",
        ]
    );
    assert_eq!(ctx.text("docs/b.md"), "# Title\n\n- one\n- two\n");
    let parts: Vec<&str> = reply.split("\n\n").collect();
    assert!(
        parts[0].starts_with("[a.rs#") && parts.last().unwrap().starts_with("[docs/b.md#"),
        "{reply}"
    );
    assert!(
        reply.contains("\n…\n"),
        "distant hunks are separated: {reply}"
    );
}

#[test]
fn a_failing_section_leaves_every_file_untouched() {
    let ctx = Ctx::numbered("a.rs", 5);
    ctx.write("b.rs", "x\n");
    let a = ctx.read("a.rs");
    let err = ctx
        .edit(&format!(
            "[a.rs#{a}]\nPUT 1.=1:\n+changed\n[b.rs#0000]\nPUT 1.=1:\n+y\n"
        ))
        .unwrap_err();
    assert!(
        err.contains("Edit rejected for b.rs: hash #0000 is not from this session."),
        "{err}"
    );
    assert_eq!(ctx.text("a.rs").lines().next(), Some("let v0001 = 1;"));
    assert_eq!(ctx.text("b.rs"), "x\n");
}

#[test]
fn stale_tag_is_rejected_with_the_way_out() {
    let ctx = Ctx::numbered("a.rs", 6);
    let tag = ctx.read("a.rs");
    // The file changes on disk at the very line the edit targets.
    let changed = ctx
        .text("a.rs")
        .replace("let v0003 = 3;", "let v0003 = 33;");
    ctx.write("a.rs", &changed);
    let current = ctx.head_tag("a.rs");
    let err = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 3.=3:\n+let v0003 = 0;\n"))
        .unwrap_err();
    assert_eq!(
        err,
        format!(
            "Edit rejected for a.rs: file changed between read and edit.\n\
             Section is bound to #{tag}, but the current file hashes to #{current}. If a prior edit in \
             this session modified this file, copy the [path#newhash] header from that edit's response; \
             otherwise re-read the file with `read` to refresh the tag before retrying.\n\n \
             1:let v0001 = 1;\n 2:let v0002 = 2;\n*3:let v0003 = 33;\n 4:let v0004 = 4;\n 5:let v0005 = 5;"
        )
    );
    assert_eq!(ctx.text("a.rs"), changed);
    // The rejection displayed the current rows, so the edit goes through under the current tag.
    ctx.edit(&format!("[a.rs#{current}]\nPUT 3.=3:\n+let v0003 = 0;\n"))
        .unwrap();
    assert!(ctx.text("a.rs").contains("let v0003 = 0;"));
}

#[test]
fn unknown_and_missing_tags_name_the_current_one() {
    let ctx = Ctx::numbered("a.rs", 4);
    ctx.write("other.rs", "other\n");
    let other = ctx.read("other.rs");
    let current = ctx.head_tag("a.rs");

    let err = ctx.edit("[a.rs#FFFF]\nPUT 2.=2:\n+x\n").unwrap_err();
    assert!(
        err.starts_with(&format!(
            "Edit rejected for a.rs: hash #FFFF is not from this session.\nThe current file hashes \
             to #{current}. If the rows below are the ones you mean, resend the edit under #{current}; \
             otherwise re-read the file with `read` and copy its [path#tag] header verbatim.\n\n \
             1:let v0001 = 1;\n*2:let v0002 = 2;"
        )),
        "{err}"
    );

    let err = ctx.edit("[a.rs]\nPUT 2.=2:\n+x\n").unwrap_err();
    assert!(
        err.starts_with(&format!(
            "Edit rejected for a.rs: the header needs this file's current tag, #{current}."
        )),
        "{err}"
    );
    let err = ctx.edit("[a.rs#TAG]\nPUT 2.=2:\n+x\n").unwrap_err();
    assert!(
        err.contains("the header needs this file's current tag"),
        "{err}"
    );

    // A tag copied from another file's read.
    let err = ctx
        .edit(&format!("[a.rs#{other}]\nPUT 2.=2:\n+x\n"))
        .unwrap_err();
    assert!(
        err.contains(&format!("Hash #{other} was issued in this session for")),
        "{err}"
    );
    assert!(err.contains("other.rs"), "{err}");

    let err = ctx.edit(&format!("[a.rs#{current}]\n")).unwrap_err();
    assert_eq!(
        err,
        format!(
            "Edit rejected for a.rs: no ops follow the header; put them under this file's current tag, #{current}."
        )
    );
    assert_eq!(ctx.text("a.rs").lines().count(), 4);
}

#[test]
fn stale_tag_recovers_when_the_anchored_lines_only_moved() {
    let ctx = Ctx::numbered("a.rs", 10);
    let tag = ctx.read("a.rs");
    // Someone else prepends two lines; line 7 is now line 9, unchanged.
    ctx.write("a.rs", &format!("// one\n// two\n{}", ctx.text("a.rs")));
    let reply = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 7.=7:\n+let v0007 = 70;\n"))
        .unwrap();
    assert_eq!(ctx.text("a.rs").lines().nth(8), Some("let v0007 = 70;"));
    assert!(
        reply.contains("Warnings:\nRecovered by remapping stale line anchors"),
        "{reply}"
    );
    assert!(reply.contains("9:let v0007 = 70;"), "{reply}");
}

#[test]
fn previous_tag_of_this_conversation_still_edits_untouched_lines() {
    let ctx = Ctx::numbered("a.rs", 10);
    let tag = ctx.read("a.rs");
    ctx.edit(&format!("[a.rs#{tag}]\nPUT 9.=9:\n+let v0009 = 90;\n"))
        .unwrap();
    // The model forgets to pick up the new header; line 2 did not move.
    let reply = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 2.=2:\n+let v0002 = 20;\n"))
        .unwrap();
    assert!(
        reply.contains("Recovered from a stale file hash using an earlier in-session snapshot"),
        "{reply}"
    );
    assert!(
        ctx.text("a.rs").contains("let v0002 = 20;\n")
            && ctx.text("a.rs").contains("let v0009 = 90;\n")
    );
}

#[test]
fn head_and_tail_inserts_ignore_a_stale_tag() {
    let ctx = Ctx::numbered("a.rs", 3);
    let tag = ctx.read("a.rs");
    ctx.write("a.rs", "totally\ndifferent\n");
    let reply = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT >$:\n+appended\n"))
        .unwrap();
    assert_eq!(ctx.text("a.rs"), "totally\ndifferent\nappended\n");
    assert!(reply.contains("despite a stale snapshot tag"), "{reply}");
}

#[test]
fn unseen_lines_are_refused_revealed_and_then_editable() {
    let ctx = Ctx::numbered("a.rs", 30);
    let tag = ctx.read_lines("a.rs", &(1..=10).collect::<Vec<_>>());
    let before = ctx.text("a.rs");
    let patch = format!("[a.rs#{tag}]\nPUT 25.=26:\n+let v0025 = 250;\n");
    let err = ctx.edit(&patch).unwrap_err();
    assert_eq!(
        err,
        format!(
            "This edit anchors to lines 25-26 of a.rs that [a.rs#{tag}] never displayed (it showed a \
             partial range, a search hit, or a folded summary). Actual file content at those lines:\n  \
             25:let v0025 = 25;\n  26:let v0026 = 26;\nVerify the content matches what you intend to \
             touch, then re-issue the edit with the same [path#tag] header — a straight retry now \
             succeeds without a re-read. If the content does NOT match, fix your line numbers."
        )
    );
    assert_eq!(ctx.text("a.rs"), before);
    ctx.edit(&patch).unwrap();
    assert!(
        ctx.text("a.rs")
            .contains("let v0024 = 24;\nlet v0025 = 250;\nlet v0027 = 27;\n")
    );

    // Seen lines stay editable; a gap insert anchored on an unseen line is guarded too.
    let ctx = Ctx::numbered("b.rs", 30);
    let tag = ctx.read_lines("b.rs", &(1..=10).collect::<Vec<_>>());
    let err = ctx
        .edit(&format!(
            "[b.rs#{tag}]\nPUT 3.=3:\n+ok\nPUT >20:\n+after twenty\n"
        ))
        .unwrap_err();
    assert!(
        err.contains("anchors to lines 20 of b.rs") && err.contains("  20:let v0020 = 20;"),
        "{err}"
    );
    assert!(
        !err.contains("  3:"),
        "seen lines are not part of the reveal: {err}"
    );
}

#[test]
fn many_unseen_lines_need_a_ranged_read() {
    let ctx = Ctx::numbered("a.rs", 100);
    let tag = ctx.read_lines("a.rs", &[1, 2, 3]);
    let patch = format!("[a.rs#{tag}]\nCUT 20.=80\n");
    let err = ctx.edit(&patch).unwrap_err();
    assert!(
        err.contains("Preview of the actual file content at the first 40 unseen line(s)"),
        "{err}"
    );
    assert!(
        err.ends_with("re-read the remainder with `a.rs:20-80` before re-issuing the edit."),
        "{err}"
    );
    // A truncated reveal does not unlock the retry.
    assert!(ctx.edit(&patch).is_err());
    assert_eq!(ctx.text("a.rs").lines().count(), 100);
}

#[test]
fn after_an_edit_only_shown_or_unshifted_lines_count_as_seen() {
    // omp `faithful_shifted_replace_applies` / `stale_shifted_replace_stays_rejected`.
    let ctx = Ctx::numbered("a.rs", 30);
    let tag0 = ctx.read("a.rs");
    ctx.edit(&format!("[a.rs#{tag0}]\nPUT >5:\n+// ins a\n+// ins b\n"))
        .unwrap();
    let tag1 = ctx.head_tag("a.rs");
    let before = ctx.text("a.rs");
    // Addressing a shifted line by its old number: line 18 now holds v0016.
    let err = ctx
        .edit(&format!(
            "[a.rs#{tag1}]\nPUT 18.=18:\n+let v0018 = 18; // edited\n"
        ))
        .unwrap_err();
    assert!(
        err.contains("never displayed") && err.contains("  18:let v0016 = 16;"),
        "{err}"
    );
    // A bodyless op on a shifted line proves nothing about what the model believes is there.
    let err = ctx.edit(&format!("[a.rs#{tag1}]\nCUT 25\n")).unwrap_err();
    assert!(err.contains("never displayed"), "{err}");
    let err = ctx
        .edit(&format!("[a.rs#{tag1}]\nPUT >22:\n+// later insert\n"))
        .unwrap_err();
    assert!(err.contains("never displayed"), "{err}");
    assert_eq!(ctx.text("a.rs"), before);
    // Old line 18 is now line 20. Addressing it as 20 with a body that restates it is safe.
    ctx.edit(&format!(
        "[a.rs#{tag1}]\nPUT 20.=20:\n+let v0018 = 18; // edited\n"
    ))
    .unwrap();
    assert_eq!(
        ctx.text("a.rs").lines().nth(19),
        Some("let v0018 = 18; // edited")
    );
    // Lines above the insert kept their numbers; the reply displayed the lines around it.
    let tag2 = ctx.head_tag("a.rs");
    ctx.edit(&format!(
        "[a.rs#{tag2}]\nPUT 2.=2:\n+let v0002 = 20;\nCUT 9\n"
    ))
    .unwrap();
    assert!(ctx.text("a.rs").contains("let v0002 = 20;\n"));
    assert!(!ctx.text("a.rs").contains("let v0007 = 7;\n"));
}

#[test]
fn crlf_bom_and_final_newline_survive() {
    let ctx = Ctx::new();
    ctx.write("win.txt", "\u{feff}one\r\ntwo\r\nthree\r\n");
    let tag = ctx.read("win.txt");
    let reply = ctx
        .edit(&format!(
            "[win.txt#{tag}]\nPUT 2.=2:\n+TWO\n+2b\nPUT >$:\n+four\n"
        ))
        .unwrap();
    assert_eq!(
        ctx.text("win.txt"),
        "\u{feff}one\r\nTWO\r\n2b\r\nthree\r\nfour\r\n"
    );
    assert!(
        !reply.contains('\r') && reply.contains("2:TWO\n3:2b"),
        "{reply}"
    );
    // The tag ignores line endings and trailing whitespace: it is the tag of the LF text.
    assert_eq!(
        ctx.head_tag("win.txt"),
        file_hash("one\nTWO\n2b\nthree\nfour\n")
    );

    ctx.write("bare.txt", "one\ntwo");
    let tag = ctx.read("bare.txt");
    ctx.edit(&format!(
        "[bare.txt#{tag}]\nPUT 2.=2:\n+TWO\nPUT >$:\n+three\n"
    ))
    .unwrap();
    assert_eq!(ctx.text("bare.txt"), "one\nTWO\nthree");

    // A patch written with CRLF row endings does not leak them into an LF file.
    ctx.write("lf.txt", "one\ntwo\n");
    let tag = ctx.read("lf.txt");
    ctx.edit(&format!("[lf.txt#{tag}]\r\nPUT 1.=1:\r\n+ONE\r\n"))
        .unwrap();
    assert_eq!(ctx.text("lf.txt"), "ONE\ntwo\n");
}

#[test]
fn empty_file_takes_head_and_tail_inserts() {
    let ctx = Ctx::new();
    ctx.write("e.txt", "");
    let tag = ctx.read("e.txt");
    assert_eq!(tag, file_hash(""));
    let reply = ctx
        .edit(&format!("[e.txt#{tag}]\nPUT >$:\n+first\n+second\n"))
        .unwrap();
    assert_eq!(ctx.text("e.txt"), "first\nsecond");
    assert!(reply.ends_with("1:first\n2:second"), "{reply}");
}

#[test]
fn creating_is_for_write_and_rem_deletes() {
    let ctx = Ctx::numbered("a.rs", 3);
    let err = ctx.edit("[new.rs#1A2B]\nPUT >$:\n+x\n").unwrap_err();
    assert_eq!(
        err,
        "File not found: new.rs. Use the write tool to create new files."
    );
    assert!(!ctx.path("new.rs").exists());

    // REM needs the current tag like any other op.
    let tag = ctx.read("a.rs");
    ctx.write("a.rs", "changed\n");
    let err = ctx.edit(&format!("[a.rs#{tag}]\nREM\n")).unwrap_err();
    assert!(err.contains("file changed between read and edit"), "{err}");
    assert!(ctx.path("a.rs").exists());
    let tag = ctx.read("a.rs");
    assert_eq!(
        ctx.edit(&format!("[a.rs#{tag}]\nREM\n")).unwrap(),
        "Deleted a.rs"
    );
    assert!(!ctx.path("a.rs").exists());
    assert!(ctx.store.head(&ctx.path("a.rs")).is_none());
}

#[test]
fn mv_renames_after_the_edits_and_carries_the_history() {
    let ctx = Ctx::numbered("a.rs", 4);
    ctx.write("taken.rs", "x\n");
    let tag = ctx.read("a.rs");
    let err = ctx
        .edit(&format!("[a.rs#{tag}]\nMV taken.rs\n"))
        .unwrap_err();
    assert!(
        err.contains("MV destination taken.rs already exists"),
        "{err}"
    );
    let err = ctx.edit(&format!("[a.rs#{tag}]\nMV ./a.rs\n")).unwrap_err();
    assert_eq!(err, "MV destination is the same as a.rs.");
    let err = ctx
        .edit(&format!("[a.rs#{tag}]\nMV ../out.rs\n"))
        .unwrap_err();
    assert!(err.contains("outside the working directory"), "{err}");

    let reply = ctx
        .edit(&format!(
            "[a.rs#{tag}]\nPUT 1.=1:\n+let first = 1;\nMV \"sub dir/b.rs\"\n"
        ))
        .unwrap();
    assert!(!ctx.path("a.rs").exists());
    assert!(
        ctx.text("sub dir/b.rs")
            .starts_with("let first = 1;\nlet v0002 = 2;\n")
    );
    let new_tag = ctx.head_tag("sub dir/b.rs");
    assert!(
        reply.starts_with(&format!(
            "[sub dir/b.rs#{new_tag}]\nMoved to sub dir/b.rs\n1:let first = 1;"
        )),
        "{reply}"
    );
    // The moved file is editable under the header of the reply; a pure rename works too.
    ctx.edit(&format!(
        "[sub dir/b.rs#{new_tag}]\nPUT 4.=4:\n+let last = 4;\n"
    ))
    .unwrap();
    let tag = ctx.head_tag("sub dir/b.rs");
    ctx.edit(&format!("[sub dir/b.rs#{tag}]\nMV c.rs\n"))
        .unwrap();
    assert!(ctx.text("c.rs").ends_with("let last = 4;\n"));
}

#[test]
fn non_utf8_files_are_refused_but_removable() {
    let ctx = Ctx::new();
    std::fs::write(ctx.path("sjis.txt"), [0x82, 0xa0, b'\n']).unwrap();
    let err = ctx.edit("[sjis.txt#1A2B]\nPUT 1.=1:\n+x\n").unwrap_err();
    assert_eq!(
        err,
        "sjis.txt is not valid UTF-8 at byte 0; refusing to edit"
    );
    assert_eq!(
        ctx.edit("[sjis.txt#1A2B]\nREM\n").unwrap(),
        "Deleted sjis.txt"
    );
    assert!(!ctx.path("sjis.txt").exists());
}

#[test]
fn a_no_op_is_reported_and_a_loop_is_stopped() {
    let ctx = Ctx::numbered("a.rs", 3);
    let tag = ctx.read("a.rs");
    let patch = format!("[a.rs#{tag}]\nPUT 2.=2:\n+let v0002 = 2;\n");
    let reply = ctx.edit(&patch).unwrap();
    assert!(
        reply.starts_with("Edits to a.rs parsed and applied cleanly, but produced no change"),
        "{reply}"
    );
    ctx.edit(&patch).unwrap();
    let err = ctx.edit(&patch).unwrap_err();
    assert!(
        err.starts_with("STOP. Edits to a.rs have been a byte-identical no-op 3 times in a row"),
        "{err}"
    );
    // A real edit resets the counter.
    ctx.edit(&format!("[a.rs#{tag}]\nPUT 2.=2:\n+let v0002 = 22;\n"))
        .unwrap();
    let tag = ctx.head_tag("a.rs");
    assert!(
        ctx.edit(&format!("[a.rs#{tag}]\nPUT 2.=2:\n+let v0002 = 22;\n"))
            .is_ok()
    );
}

#[test]
fn registers_move_lines_across_files_and_calls() {
    let ctx = Ctx::new();
    ctx.write("src.rs", "fn keep() {}\nfn moved() {\n    body();\n}\n");
    ctx.write("dst.rs", "// destination\n");
    let (src, dst) = (ctx.read("src.rs"), ctx.read("dst.rs"));
    ctx.edit(&format!(
        "[src.rs#{src}]\nCUT 2.=4 @fn\n[dst.rs#{dst}]\nPUT >1 @fn\n"
    ))
    .unwrap();
    assert_eq!(ctx.text("src.rs"), "fn keep() {}\n");
    assert_eq!(
        ctx.text("dst.rs"),
        "// destination\nfn moved() {\n    body();\n}\n"
    );

    // A named register is still there in a later call; the anonymous one is not.
    let src = ctx.head_tag("src.rs");
    ctx.edit(&format!("[src.rs#{src}]\nPUT >$ @fn\n")).unwrap();
    assert_eq!(
        ctx.text("src.rs"),
        "fn keep() {}\nfn moved() {\n    body();\n}\n"
    );
    let src = ctx.head_tag("src.rs");
    ctx.edit(&format!("[src.rs#{src}]\nCUT 1\nPUT >$\n"))
        .unwrap();
    assert!(ctx.text("src.rs").ends_with("}\nfn keep() {}\n"));
    let src = ctx.head_tag("src.rs");
    let err = ctx.edit(&format!("[src.rs#{src}]\nPUT >$\n")).unwrap_err();
    assert!(err.contains("Nothing to paste"), "{err}");
    // A rejected call does not commit its registers.
    let err = ctx
        .edit(&format!(
            "[src.rs#{src}]\nCUT 1 @lost\n[nope.rs#1A2B]\nPUT >$ @lost\n"
        ))
        .unwrap_err();
    assert!(err.contains("File not found: nope.rs"), "{err}");
    let reply = ctx
        .edit(&format!("[src.rs#{src}]\nPUT >$ @lost\n"))
        .unwrap();
    assert!(reply.contains("`@lost` was empty"), "{reply}");
}

#[test]
fn two_headers_for_one_file_and_a_wrong_directory() {
    let ctx = Ctx::numbered("src/a.rs", 5);
    let tag = ctx.read("src/a.rs");
    let err = ctx
        .edit(&format!(
            "[src/a.rs#{tag}]\nCUT 1\n[src/./a.rs#{tag}]\nCUT 2\n"
        ))
        .unwrap_err();
    assert!(
        err.contains(
            "Multiple hashline sections resolve to the same file (src/a.rs and src/./a.rs)"
        ),
        "{err}"
    );

    // Right file name and tag, wrong directory: the tag finds the file.
    let reply = ctx.edit(&format!("[a.rs#{tag}]\nCUT 1\n")).unwrap();
    assert!(reply.starts_with("[src/a.rs#"), "{reply}");
    assert!(
        reply.contains("Path \"a.rs\" does not exist; matched its filename and snapshot tag"),
        "{reply}"
    );
    assert_eq!(ctx.text("src/a.rs").lines().count(), 4);
}

#[test]
fn wide_lines_need_a_raw_read() {
    let ctx = Ctx::new();
    let wide = "x".repeat(MAX_COLUMNS + 1);
    ctx.write("min.js", &format!("short\n{wide}\n"));
    // Tag known only from its value (no snapshot in this conversation, e.g. after a restart).
    let tag = ctx.head_tag("min.js");
    let err = ctx
        .edit(&format!("[min.js#{tag}]\nPUT 2.=2:\n+y\n"))
        .unwrap_err();
    assert_eq!(
        err,
        "This edit anchors to lines 2 of min.js, which exceed the display column cap, and no \
         retained read shows them in full. Read `min.js:2:raw` for their full content, then \
         re-issue the edit."
    );
    // Shown but cut: the snapshot says line 2 was never displayed in full.
    let tag = ctx.read_lines("min.js", &[1]);
    let err = ctx
        .edit(&format!("[min.js#{tag}]\nPUT 2.=2:\n+y\n"))
        .unwrap_err();
    assert!(
        err.contains("were not fully displayed. Read `min.js:2:raw`"),
        "{err}"
    );
    // After the raw read it is editable.
    let tag = ctx.read_lines("min.js", &[2]);
    ctx.edit(&format!("[min.js#{tag}]\nPUT 2.=2:\n+y\n"))
        .unwrap();
    assert_eq!(ctx.text("min.js"), "short\ny\n");
}

#[test]
fn files_too_large_to_snapshot_are_still_editable_by_tag() {
    let ctx = Ctx::new();
    let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
    let text = line.repeat(store::MAX_SNAPSHOT_FILE_BYTES / line.len() + 2);
    ctx.write("big.txt", &text);
    let tag = ctx.read("big.txt");
    assert!(ctx.store.head(&ctx.path("big.txt")).is_none());
    let reply = ctx
        .edit(&format!("[big.txt#{tag}]\nPUT 3.=3:\n+changed\n"))
        .unwrap();
    assert!(reply.contains("3:changed"), "{reply}");
    assert_eq!(ctx.text("big.txt").lines().nth(2), Some("changed"));
    assert_eq!(
        ctx.text("big.txt").len(),
        text.len() - line.len() + "changed\n".len()
    );
}

#[test]
fn malformed_input_says_what_a_patch_looks_like() {
    let ctx = Ctx::numbered("a.rs", 3);
    let tag = ctx.read("a.rs");
    let err = ctx.edit("PUT 1.=1:\n+x\n").unwrap_err();
    assert!(
        err.contains("input must begin with \"[PATH#HASH]\"")
            && err.contains("Example: \"[src/foo.ts#1A2B]\""),
        "{err}"
    );
    let err = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 3.=1:\n+x\n"))
        .unwrap_err();
    assert!(
        err.contains("Invalid absolute range: start 3, end 1"),
        "{err}"
    );
    let err = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 9.=9:\n+x\n"))
        .unwrap_err();
    assert!(err.contains("Line 9 does not exist"), "{err}");
    let err = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 1*:\n+x\n"))
        .unwrap_err();
    assert!(
        err.contains("Block locators") && err.contains("Use a concrete line range."),
        "{err}"
    );
    let err = ctx.edit("").unwrap_err();
    assert!(err.contains("input must begin with"), "{err}");
    assert_eq!(ctx.text("a.rs").lines().count(), 3);

    // Recoverable slips are applied and reported.
    let reply = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 2.=2:\nlet bare = 2;\n"))
        .unwrap();
    assert!(
        reply.contains("Warnings:\nAuto-prefixed bare body row(s) with `+`."),
        "{reply}"
    );
    assert!(ctx.text("a.rs").contains("let bare = 2;\n"));
}

// ---------------------------------------------------------------------------------------------
// Safety of the write itself: the final check, the per-file lock, chance tag matches, rollback

#[test]
fn a_change_after_validation_is_refused_like_a_stale_tag() {
    let ctx = Ctx::numbered("a.rs", 3);
    ctx.write("b.rs", "b\n");
    let tag_a = ctx.read("a.rs");
    let tag_b = ctx.read("b.rs");
    let changed_on_disk = ctx.path("b.rs");
    commit::faults::before_commit(move || std::fs::write(changed_on_disk, "B\n").unwrap());
    let err = ctx
        .edit(&format!(
            "[a.rs#{tag_a}]\nPUT 1.=1:\n+let a = 1;\n[b.rs#{tag_b}]\nPUT 1.=1:\n+b2\n"
        ))
        .unwrap_err();
    let new_tag = ctx.head_tag("b.rs");
    assert!(
        err.starts_with("Edit rejected for b.rs: file changed between read and edit.")
            && err.contains(&format!(
                "bound to #{tag_b}, but the current file hashes to #{new_tag}"
            ))
            && err.contains("*1:B"),
        "{err}"
    );
    // Nothing of the call was written, not even the file that had not changed.
    assert_eq!(ctx.text("a.rs").lines().next(), Some("let v0001 = 1;"));
    assert_eq!(ctx.text("b.rs"), "B\n");

    // A change that keeps the tag (trailing whitespace only) is caught by the bytes.
    let tag = ctx.read("a.rs");
    let changed_on_disk = ctx.path("a.rs");
    let spaced = ctx.text("a.rs").replacen(";\n", "; \n", 1);
    commit::faults::before_commit(move || std::fs::write(changed_on_disk, spaced).unwrap());
    let err = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 2.=2:\n+let two = 2;\n"))
        .unwrap_err();
    assert!(
        err.contains(&format!("the current file still hashes to #{tag}")),
        "{err}"
    );
    assert_eq!(ctx.text("a.rs").lines().nth(1), Some("let v0002 = 2;"));
    // The rejection showed the current rows, so the same edit now goes through.
    ctx.edit(&format!("[a.rs#{tag}]\nPUT 2.=2:\n+let two = 2;\n"))
        .unwrap();
    assert_eq!(
        ctx.text("a.rs"),
        "let v0001 = 1; \nlet two = 2;\nlet v0003 = 3;\n"
    );

    // A deleted file, and an MV destination that appeared meanwhile.
    let tag = ctx.read("a.rs");
    let gone = ctx.path("a.rs");
    commit::faults::before_commit(move || std::fs::remove_file(gone).unwrap());
    let err = ctx.edit(&format!("[a.rs#{tag}]\nREM\n")).unwrap_err();
    assert_eq!(err, messages::file_not_found("a.rs"));
    let tag = ctx.read("b.rs");
    let taken = ctx.path("c.rs");
    commit::faults::before_commit(move || std::fs::write(taken, "c\n").unwrap());
    let err = ctx.edit(&format!("[b.rs#{tag}]\nMV c.rs\n")).unwrap_err();
    assert!(err.contains("MV destination c.rs already exists"), "{err}");
    assert_eq!(
        (ctx.text("b.rs"), ctx.text("c.rs")),
        ("B\n".into(), "c\n".into())
    );
}

#[test]
fn concurrent_edits_of_one_file_never_lose_an_update() {
    let ctx = Ctx::numbered("a.rs", 5);
    // The main thread and a task: separate stores, one file, the same tag.
    let main = EditStore::new();
    let task = EditStore::new();
    let text = FileText::new(&ctx.text("a.rs")).text;
    let tag = main.record(&ctx.path("a.rs"), &text, None);
    assert_eq!(task.record(&ctx.path("a.rs"), &text, None), tag);
    // Both validate against the same content before either writes.
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let results: Vec<Result<String, String>> = std::thread::scope(|scope| {
        let runs = [(&main, 1, "let main = 1;"), (&task, 5, "let task = 5;")].map(
            |(store, line, body)| {
                let barrier = barrier.clone();
                let ctx = &ctx;
                let tag = &tag;
                scope.spawn(move || {
                    commit::faults::before_commit(move || {
                        barrier.wait();
                    });
                    ctx.edit_in(
                        store,
                        &format!("[a.rs#{tag}]\nPUT {line}.={line}:\n+{body}\n"),
                    )
                })
            },
        );
        runs.map(|run| run.join().unwrap()).into()
    });
    let won: Vec<usize> = (0..2).filter(|i| results[*i].is_ok()).collect();
    assert_eq!(won.len(), 1, "{results:?}");
    let lost = 1 - won[0];
    let err = results[lost].as_ref().unwrap_err();
    assert!(err.contains("file changed between read and edit"), "{err}");
    let final_text = ctx.text("a.rs");
    let (winner, loser) = if won[0] == 0 {
        ("let main = 1;", "let task = 5;")
    } else {
        ("let task = 5;", "let main = 1;")
    };
    assert!(
        final_text.contains(winner) && !final_text.contains(loser),
        "{final_text}"
    );
}

#[test]
fn the_file_lock_makes_holders_of_a_path_take_turns() {
    let ctx = Ctx::new();
    let (a, b) = (ctx.path("a"), ctx.path("b"));
    let held = lock_files([a.clone()]);
    let acquired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waiter = {
        let acquired = acquired.clone();
        std::thread::spawn(move || {
            let _lock = lock_files([b, a]);
            acquired.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!acquired.load(std::sync::atomic::Ordering::SeqCst));
    // Other paths are not blocked meanwhile.
    drop(lock_files([ctx.path("c")]));
    drop(held);
    waiter.join().unwrap();
    assert!(acquired.load(std::sync::atomic::Ordering::SeqCst));
}

/// Two different contents whose 4-hex tags are equal (about 300 tries by the birthday bound).
fn colliding_texts() -> (String, String) {
    let mut tags = HashMap::new();
    for i in 0.. {
        let text = format!("let value = {i};\nfn keep() {{}}\n");
        if let Some(first) = tags.insert(file_hash(&text), text.clone()) {
            return (first, text);
        }
    }
    unreachable!()
}

#[test]
fn a_tag_that_matches_other_content_by_chance_is_stale() {
    let ctx = Ctx::new();
    let (seen, other) = colliding_texts();
    ctx.write("a.rs", &seen);
    let tag = ctx.read("a.rs");
    // Another writer leaves content with the same 4 hex digits.
    ctx.write("a.rs", &other);
    assert_eq!(ctx.head_tag("a.rs"), tag);
    let err = ctx
        .edit(&format!("[a.rs#{tag}]\nPUT 1.=1:\n+let value = -1;\n"))
        .unwrap_err();
    assert!(
        err.starts_with("Edit rejected for a.rs: file changed between read and edit.")
            && err.contains(&format!("the current file still hashes to #{tag}"))
            && err.contains(&format!("1:{}", other.lines().next().unwrap())),
        "{err}"
    );
    assert_eq!(ctx.text("a.rs"), other);
    // The rejection showed the current content under that tag: resending applies to it.
    ctx.edit(&format!("[a.rs#{tag}]\nPUT 1.=1:\n+let value = -1;\n"))
        .unwrap();
    assert_eq!(ctx.text("a.rs"), "let value = -1;\nfn keep() {}\n");
}

#[test]
fn files_too_large_to_snapshot_still_catch_a_chance_tag_match() {
    let ctx = Ctx::new();
    let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde\n";
    let body = line.repeat(store::MAX_SNAPSHOT_FILE_BYTES / line.len() + 2);
    let _collide = store::force_tag("ABCD");
    ctx.write("big.txt", &format!("first\n{body}"));
    let tag = ctx.read_lines("big.txt", &[1, 2, 3]);
    assert_eq!(tag, "ABCD");
    assert!(ctx.store.head(&ctx.path("big.txt")).is_none());
    ctx.write("big.txt", &format!("second\n{body}"));
    let err = ctx
        .edit("[big.txt#ABCD]\nPUT 2.=2:\n+changed\n")
        .unwrap_err();
    assert!(
        err.contains("the current file still hashes to #ABCD") && err.contains("2:0123"),
        "{err}"
    );
    assert!(ctx.text("big.txt").starts_with("second\n0123"));
    ctx.edit("[big.txt#ABCD]\nPUT 2.=2:\n+changed\n").unwrap();
    assert!(ctx.text("big.txt").starts_with("second\nchanged\n0123"));
}

/// a.txt (CRLF, rewritten), b.txt (REM), c.txt (MV into a new directory), e.txt (rewritten).
fn four_file_call(ctx: &Ctx) -> String {
    ctx.write("a.txt", "one\r\ntwo\r\n");
    ctx.write("b.txt", "bee\n");
    ctx.write("c.txt", "sea\n");
    ctx.write("e.txt", "eel\n");
    let tags: Vec<String> = ["a.txt", "b.txt", "c.txt", "e.txt"]
        .iter()
        .map(|name| ctx.read(name))
        .collect();
    format!(
        "[a.txt#{}]\nPUT 1.=1:\n+ONE\n[b.txt#{}]\nREM\n[c.txt#{}]\nPUT 1.=1:\n+SEA\nMV d/c2.txt\n\
         [e.txt#{}]\nPUT 1.=1:\n+EEL\n",
        tags[0], tags[1], tags[2], tags[3]
    )
}

fn assert_untouched(ctx: &Ctx) {
    assert_eq!(std::fs::read(ctx.path("a.txt")).unwrap(), b"one\r\ntwo\r\n");
    assert_eq!(ctx.text("b.txt"), "bee\n");
    assert_eq!(ctx.text("c.txt"), "sea\n");
    assert!(!ctx.path("d/c2.txt").exists());
    assert_eq!(ctx.text("e.txt"), "eel\n");
}

#[test]
fn a_failed_write_puts_back_the_files_already_written() {
    let ctx = Ctx::new();
    let patch = four_file_call(&ctx);
    commit::faults::fail(commit::faults::Kind::Write, &ctx.path("e.txt"), 0);
    let err = ctx.edit(&patch).unwrap_err();
    assert_eq!(
        err,
        "Cannot write `e.txt`: injected failure. The files this call had already changed were \
         put back, so no file was changed:\n\
         - `a.txt`: restored to its content before this call\n\
         - `b.txt`: restored (this call had deleted it)\n\
         - `d/c2.txt`: removed again (it was the MV destination)\n\
         - `c.txt`: restored (this call had moved it away)"
    );
    assert_untouched(&ctx);
    // The store did not move on: the tags from the reads still work.
    ctx.edit(&patch).unwrap();
    assert_eq!(ctx.text("a.txt"), "ONE\r\ntwo\r\n");
    assert!(!ctx.path("b.txt").exists() && !ctx.path("c.txt").exists());
    assert_eq!(ctx.text("d/c2.txt"), "SEA\n");
    assert_eq!(ctx.text("e.txt"), "EEL\n");
}

#[test]
fn a_failed_rem_or_mv_is_rolled_back_too() {
    // The REM fails: only a.txt had been written.
    let ctx = Ctx::new();
    let patch = four_file_call(&ctx);
    commit::faults::fail(commit::faults::Kind::Remove, &ctx.path("b.txt"), 0);
    let err = ctx.edit(&patch).unwrap_err();
    assert!(
        err.starts_with("Cannot write `b.txt`: injected failure. The files this call")
            && err.ends_with("- `a.txt`: restored to its content before this call"),
        "{err}"
    );
    assert_untouched(&ctx);

    // The MV wrote its destination but cannot remove the source.
    let ctx = Ctx::new();
    let patch = four_file_call(&ctx);
    commit::faults::fail(commit::faults::Kind::Remove, &ctx.path("c.txt"), 0);
    let err = ctx.edit(&patch).unwrap_err();
    assert!(
        err.starts_with("Cannot write `c.txt`: injected failure.")
            && err.contains("- `d/c2.txt`: removed again (it was the MV destination)"),
        "{err}"
    );
    assert_untouched(&ctx);

    // The first file fails: nothing had been changed.
    let ctx = Ctx::new();
    let patch = four_file_call(&ctx);
    commit::faults::fail(commit::faults::Kind::Write, &ctx.path("a.txt"), 0);
    let err = ctx.edit(&patch).unwrap_err();
    assert!(err.ends_with("No file was changed."), "{err}");
}

#[test]
fn a_failed_rollback_says_what_state_each_file_is_in() {
    let ctx = Ctx::new();
    let patch = four_file_call(&ctx);
    // a.txt takes the edit, then refuses its restore; the MV source cannot come back either;
    // e.txt refuses both its write and its restore.
    commit::faults::fail(commit::faults::Kind::Write, &ctx.path("a.txt"), 1);
    commit::faults::fail(commit::faults::Kind::Write, &ctx.path("c.txt"), 0);
    commit::faults::fail(commit::faults::Kind::Write, &ctx.path("e.txt"), 0);
    commit::faults::fail(commit::faults::Kind::Write, &ctx.path("e.txt"), 0);
    let err = ctx.edit(&patch).unwrap_err();
    assert_eq!(
        err,
        "Cannot write `e.txt`: injected failure. Putting this call's changes back failed too, \
         so the files are left in this state; files of later sections were not touched:\n\
         - `a.txt`: keeps the new content written by this call (undoing failed: injected \
         failure)\n\
         - `b.txt`: restored (this call had deleted it)\n\
         - `d/c2.txt`: kept with the edited content, because `c.txt` could not be restored\n\
         - `c.txt`: stays deleted; its edited content is at the MV destination (undoing \
         failed: injected failure)\n\
         - `e.txt`: its write failed and so did restoring it; its content may be incomplete, \
         check it (undoing failed: injected failure)"
    );
    assert_eq!(std::fs::read(ctx.path("a.txt")).unwrap(), b"ONE\r\ntwo\r\n");
    assert_eq!(ctx.text("b.txt"), "bee\n");
    assert!(!ctx.path("c.txt").exists());
    assert_eq!(ctx.text("d/c2.txt"), "SEA\n");
    assert_eq!(ctx.text("e.txt"), "eel\n");
}
