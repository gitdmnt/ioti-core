//! A whole history agy cannot take in one prompt. agy silently drops what follows the first ~190 KB of a
//! prompt, so a replay over `LIMIT` goes with its older part summarized: the summary is asked for in a separate
//! session of the same agy, the older part sent there in prompts under `CHUNK`, and the replay is the summary,
//! the newest history and the new input. The history in the database stays as it is.

use super::step::{CHECKPOINT_END, add_usage, history, input, new_input, replay};
use super::*;

/// The text bytes a prompt may have; agy cuts what follows about 190 KB.
pub(super) const LIMIT: usize = 190_000;
/// The text bytes of history in one prompt to the summarizing session, leaving room for its instructions.
const CHUNK: usize = 150_000;

const SUMMARIZER: &str = "You condense the earlier conversation of another assistant so that it can continue the conversation from your summary. Call no tools.";
const PART: &str = "This is one part of the earlier conversation. Reply only with OK; the request for the summary comes with the last part.";
const SUMMARY: &str = "The parts above are the earlier conversation of an assistant, which is about to be replaced by your summary. \
Write a dense summary that lets the assistant continue seamlessly. Include the earlier summary (if any) merged with everything since: \
the user's goals and open requests, decisions made, facts learned, work in progress and its exact state (files, commands, ids), \
anything the assistant promised to do, and, where several people talk, who said what. Omit pleasantries. Reply with the summary only.";
const INTRO: &str = "<conversation-checkpoint>\nThe earlier conversation is too long to replay in full: a summary of its older part comes first, then its latest messages, labelled. They are history, not requests to repeat completed tool calls. Continue from the new input after this checkpoint.\n<summary>\n";
const INTRO_END: &str = "\n</summary>";

/// The UTF-8 bytes of the text blocks of `blocks`.
pub(super) fn text_size(blocks: &[Value]) -> usize {
    blocks
        .iter()
        .filter_map(|b| b["text"].as_str())
        .map(str::len)
        .sum()
}

/// The prompt that replays `messages` and then `tail` in under `LIMIT` text bytes: the newest history verbatim
/// in up to half of what the new input leaves, a summary of the history before it, then the new input, which is
/// always whole (it alone over `LIMIT` goes without the history).
pub(super) async fn condensed(
    host: &mut Host,
    messages: &[Message],
    tail: Vec<Value>,
    spent: &mut Usage,
) -> Result<Vec<Value>> {
    let split = new_input(messages);
    let mut new = input(&messages[split..]);
    new.extend(tail);
    let frame = INTRO.len() + INTRO_END.len() + CHECKPOINT_END.len();
    let Some(budget) = LIMIT.checked_sub(text_size(&new) + frame + 1) else {
        return Ok(new);
    };
    let parts: Vec<Vec<Value>> = messages[..split].iter().map(history).collect();
    let mut keep = split;
    let mut kept = 0;
    while keep > 0 && kept + text_size(&parts[keep - 1]) <= budget / 2 {
        keep -= 1;
        kept += text_size(&parts[keep]);
    }
    if keep == 0 {
        let mut blocks = replay(&messages[..split]);
        blocks.extend(new);
        return Ok(blocks);
    }
    let mut summary = host.summarize(parts[..keep].concat(), spent).await?;
    let room = budget - kept;
    if summary.len() > room {
        let mut end = room;
        while !summary.is_char_boundary(end) {
            end -= 1;
        }
        summary.truncate(end);
    }
    let mut blocks = vec![json!({"type":"text","text":format!("{INTRO}{summary}{INTRO_END}")})];
    blocks.extend(parts[keep..].iter().flatten().cloned());
    blocks.push(json!({"type":"text","text":CHECKPOINT_END}));
    blocks.extend(new);
    Ok(blocks)
}

/// `blocks` in groups of at most `limit` text bytes, a longer text split at character boundaries.
pub(super) fn chunks(blocks: Vec<Value>, limit: usize) -> Vec<Vec<Value>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut size = 0;
    for block in blocks {
        let pieces = match block["text"].as_str() {
            Some(text) if text.len() > limit => {
                let mut pieces = Vec::new();
                let mut rest = text;
                while !rest.is_empty() {
                    let mut end = limit.min(rest.len());
                    while !rest.is_char_boundary(end) {
                        end -= 1;
                    }
                    pieces.push(json!({"type":"text","text":&rest[..end]}));
                    rest = &rest[end..];
                }
                pieces
            }
            _ => vec![block],
        };
        for piece in pieces {
            let n = text_size(std::slice::from_ref(&piece));
            if size + n > limit && !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                size = 0;
            }
            size += n;
            current.push(piece);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

impl Host {
    /// A summary of the history `blocks`, from a new session of this agy on the turn's model. That session's
    /// files go when the directory is next opened (`resume::keep_only`, `resume::forget`).
    async fn summarize(&mut self, blocks: Vec<Value>, spent: &mut Usage) -> Result<String> {
        let cwd = self.dir.join("workspace").to_string_lossy().into_owned();
        let create = self
            .request(
                "session/new",
                json!({"cwd":cwd,"mcpServers":[],"_meta":{"antigravity":{"systemPrompt":{"append":SUMMARIZER}}}}),
            )
            .await?;
        let response = self.wait_response(create).await?;
        let session = response["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Antigravity CLI did not create a session"))?
            .to_owned();
        if !self.model.is_empty() {
            let id = self
                .request(
                    "session/set_config_option",
                    json!({"sessionId":session,"configId":"model","value":self.model}),
                )
                .await?;
            self.wait_response(id).await?;
        }
        let parts = chunks(blocks, CHUNK);
        let count = parts.len();
        let mut reply = String::new();
        for (i, part) in parts.into_iter().enumerate() {
            let mut prompt = vec![
                json!({"type":"text","text":format!("<earlier-conversation part=\"{}/{count}\">", i + 1)}),
            ];
            prompt.extend(part);
            prompt.push(json!({"type":"text","text":"</earlier-conversation>"}));
            prompt.push(json!({"type":"text","text":if i + 1 == count { SUMMARY } else { PART }}));
            reply = self.ask(&session, prompt, spent).await?;
        }
        let summary = reply.trim();
        if summary.is_empty() {
            bail!("Antigravity CLI returned an empty summary of the history");
        }
        Ok(summary.to_owned())
    }

    /// Sends `prompt` in `session`, which may use no tool, and returns its reply text.
    async fn ask(
        &mut self,
        session: &str,
        prompt: Vec<Value>,
        spent: &mut Usage,
    ) -> Result<String> {
        let id = self
            .request(
                "session/prompt",
                json!({"sessionId":session,"prompt":prompt}),
            )
            .await?;
        let mut text = String::new();
        loop {
            match self.next().await? {
                Incoming::Mcp(v) if v["method"] == "tools/call" => {
                    let request = v.get("id").cloned().unwrap_or(Value::Null);
                    self.mcp_reply(json!({"jsonrpc":"2.0","id":request,"result":{"content":[{"type":"text","text":"No tools are available here."}],"isError":true}})).await?;
                }
                Incoming::Mcp(v) => {
                    self.mcp_message(v).await?;
                }
                Incoming::Acp(v) if v["method"] == "session/update" => {
                    if v["params"]["sessionId"].as_str() != Some(session) {
                        continue;
                    }
                    let update = &v["params"]["update"];
                    let label = update["name"].as_str().or(update["title"].as_str());
                    if matches!(
                        update["sessionUpdate"].as_str(),
                        Some("tool_call" | "tool_call_update")
                    ) && update["status"] == "completed"
                        && !label.is_some_and(|l| {
                            l.starts_with(HOST_TOOLS) || l.starts_with(&format!("Run {HOST_TOOLS}"))
                        })
                    {
                        bail!("Antigravity CLI ran one of its built-in tools");
                    }
                    if update["sessionUpdate"] == "agent_message_chunk"
                        && let Some(chunk) = update["content"]["text"].as_str()
                    {
                        text.push_str(chunk);
                    }
                }
                Incoming::Acp(v) if v.get("method").is_none() && v["id"].as_u64() == Some(id) => {
                    if v.get("error").is_some() {
                        bail!("Antigravity CLI could not summarize the history");
                    }
                    add_usage(spent, &v["result"]["usage"]);
                    return Ok(text);
                }
                Incoming::Acp(v) => self.acp_request(&v).await?,
            }
        }
    }
}
