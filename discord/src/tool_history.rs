use ioti_core::i18n::Lang;
use ioti_core::platform::ToolCall;

use crate::split;

pub(super) fn calls(lang: Lang, content: &[ToolCall]) -> Vec<String> {
    content
        .iter()
        .map(|call| format_call(lang, &call.name, &call.arguments.to_string()))
        .collect()
}

fn format_call(lang: Lang, name: &str, args: &str) -> String {
    let (head, tail) = match lang {
        Lang::Ja => (format!("> -# ツール {name} を使ったよ (引数: "), ")"),
        Lang::En => (format!("> -# Used tool {name} (arguments: "), ")"),
    };
    // Keep even an unusually long tool name within Discord's limit.
    let head: String = head.chars().take(split::LIMIT - 2).collect();
    let room = split::LIMIT - head.chars().count() - tail.len();
    let truncated = args.chars().count() > room;
    let args: String = args
        .chars()
        .take(room.saturating_sub(usize::from(truncated)))
        .collect();
    format!("{head}{args}{}{tail}", if truncated { "…" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_compact_arguments_in_both_languages() {
        let args = serde_json::json!({"query": "猫"}).to_string();
        assert_eq!(
            format_call(Lang::Ja, "search", &args),
            "> -# ツール search を使ったよ (引数: {\"query\":\"猫\"})"
        );
        assert_eq!(
            format_call(Lang::En, "search", &args),
            "> -# Used tool search (arguments: {\"query\":\"猫\"})"
        );
    }

    #[test]
    fn truncates_unicode_to_discord_limit() {
        let text = format_call(Lang::Ja, "search", &"猫".repeat(4000));
        assert_eq!(text.chars().count(), split::LIMIT);
        assert!(text.ends_with("…)"));
    }

    #[test]
    fn preserves_tool_order() {
        let content = vec![
            ToolCall {
                name: "first".into(),
                arguments: serde_json::json!({"n": 1}),
            },
            ToolCall {
                name: "second".into(),
                arguments: serde_json::json!({"n": 2}),
            },
        ];
        let lines = calls(Lang::Ja, &content);
        assert_eq!(
            lines,
            [
                "> -# ツール first を使ったよ (引数: {\"n\":1})",
                "> -# ツール second を使ったよ (引数: {\"n\":2})"
            ]
        );
    }
}
