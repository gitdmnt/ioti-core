//! Splitting a reply into Discord messages (2,000 characters each) without breaking its Markdown.

/// Discord's message length limit, in characters (`chars`, as Discord and twilight-validate count).
pub const LIMIT: usize = 2000;

const FENCE: &str = "```";

/// Splits `text` into parts of at most `limit` characters, at line breaks where it can (a line longer than
/// a part is cut at a space, else anywhere). A code block cut in two is closed at the end of one part and
/// reopened with the same opening line (language) at the start of the next, so each part renders alone.
/// Blank parts are dropped.
pub fn split(text: &str, limit: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0;
    // The opening line of the code block `cur` is inside of, if any.
    let mut fence: Option<String> = None;
    for line in text.split_inclusive('\n') {
        let mut rest = line;
        loop {
            // Room left once the open block (if any) is closed: "\n```".
            let close = if fence.is_some() { FENCE.len() + 1 } else { 0 };
            let len = rest.chars().count();
            if cur_len + len + close <= limit {
                cur.push_str(rest);
                cur_len += len;
                break;
            }
            let reopen = fence.as_ref().map_or(0, |f| f.chars().count() + 1);
            if cur_len > reopen {
                flush(&mut parts, &mut cur, &mut cur_len, fence.as_deref());
                continue;
            }
            // The line alone does not fit an empty part: cut it.
            let room = limit.saturating_sub(cur_len + close).max(1);
            let (head, tail) = cut(rest, room);
            cur.push_str(head);
            cur_len += head.chars().count();
            flush(&mut parts, &mut cur, &mut cur_len, fence.as_deref());
            rest = tail;
            if rest.is_empty() {
                break;
            }
        }
        if line.trim_start().starts_with(FENCE) {
            fence = match fence {
                Some(_) => None,
                None => Some(line.trim_end().to_string()),
            };
        }
    }
    let done = cur.trim().to_string();
    let reopened = fence.as_ref().is_some_and(|f| done == f.trim());
    if !done.is_empty() && !reopened {
        parts.push(done);
    }
    parts
}

/// Ends the current part (closing an open code block) and starts the next (reopening it).
fn flush(parts: &mut Vec<String>, cur: &mut String, cur_len: &mut usize, fence: Option<&str>) {
    let mut done = cur.trim_end().to_string();
    if let Some(f) = fence {
        done.push('\n');
        done.push_str(FENCE);
        cur.clear();
        cur.push_str(f);
        cur.push('\n');
    } else {
        cur.clear();
    }
    *cur_len = cur.chars().count();
    if !done.trim().is_empty() {
        parts.push(done);
    }
}

/// The first at most `room` characters of `s`, ended at the last space in its second half when there is one.
fn cut(s: &str, room: usize) -> (&str, &str) {
    let end = s.char_indices().nth(room).map_or(s.len(), |(i, _)| i);
    let head = &s[..end];
    let at = head
        .char_indices()
        .rev()
        .find(|&(i, c)| c == ' ' && head[..i].chars().count() >= room / 2)
        .map_or(end, |(i, _)| i + 1);
    s.split_at(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lens(parts: &[String]) -> Vec<usize> {
        parts.iter().map(|p| p.chars().count()).collect()
    }

    #[test]
    fn short_text_is_one_part() {
        assert_eq!(split("hello\n\nworld", LIMIT), ["hello\n\nworld"]);
        assert!(split("  \n ", LIMIT).is_empty());
    }

    #[test]
    fn splits_at_line_breaks_within_the_limit() {
        let text = (0..300)
            .map(|i| format!("行 {i} です"))
            .collect::<Vec<_>>()
            .join("\n");
        let parts = split(&text, 200);
        assert!(parts.len() > 1);
        assert!(lens(&parts).iter().all(|&n| n <= 200), "{:?}", lens(&parts));
        assert_eq!(parts.join("\n"), text, "nothing lost or reordered");
    }

    #[test]
    fn a_long_line_is_cut_at_a_space() {
        let text = "word ".repeat(100);
        let parts = split(&text, 60);
        assert!(lens(&parts).iter().all(|&n| n <= 60));
        assert!(parts.iter().all(|p| p.ends_with("word")), "{parts:?}");
        let spaceless = "あ".repeat(130);
        assert_eq!(lens(&split(&spaceless, 60)), [60, 60, 10]);
    }

    #[test]
    fn a_code_block_cut_in_two_is_closed_and_reopened() {
        let code = (0..40)
            .map(|i| format!("let x{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!("Intro\n```rust\n{code}\n```\nAfter");
        let parts = split(&text, 120);
        assert!(lens(&parts).iter().all(|&n| n <= 120), "{:?}", lens(&parts));
        for p in &parts {
            assert_eq!(p.matches(FENCE).count() % 2, 0, "unbalanced part: {p}");
        }
        assert!(parts[1].starts_with("```rust\n"), "{}", parts[1]);
        assert!(parts.last().unwrap().ends_with("After"));
    }
}
