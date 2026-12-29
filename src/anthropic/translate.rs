//! Anthropic Messages ⇄ OpenAI chat translation, including the streaming state
//! machine (port of src/anthropic/translate.cpp). JSON text goes through
//! crate::io::json so it matches nlohmann's `dump()` byte for byte.

use serde_json::{json, Value};
use std::collections::BTreeMap;

/// A tool call being assembled across streamed deltas.
#[derive(Debug, Default, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Everything `stream_chunk_to_anthropic` needs to remember between chunks of
/// one response. `tool_calls` and the slot maps are ordered (`BTreeMap`, not a
/// hash map) because `stream_close_to_anthropic` emits tool_use blocks in slot
/// order, matching the C++ `std::map`'s iteration order.
#[derive(Debug, Clone)]
pub struct StreamState {
    pub opened: bool,
    pub block_open: bool,
    pub text_index: i32,
    pub thinking_open: bool,
    pub thinking_index: i32,
    pub next_index: i32,
    pub failed: bool,
    pub closed: bool,
    pub message_id: String,
    pub model: String,
    pub stop_reason: String,
    pub input_tokens: i32,
    pub output_tokens: i32,
    /// `prompt_tokens_details.cached_tokens` when upstream reported it; None
    /// keeps the usage block exactly as it was before cache reporting.
    pub cached_tokens: Option<i32>,
    pub input_estimate: i32,
    pub output_chars: i32,
    pub tool_calls: BTreeMap<i32, ToolCall>,
    pub tool_slot_by_index: BTreeMap<i32, i32>,
    pub tool_slot_by_id: BTreeMap<String, i32>,
    pub next_tool_slot: i32,
}

impl Default for StreamState {
    fn default() -> Self {
        StreamState {
            opened: false,
            block_open: false,
            text_index: -1,
            thinking_open: false,
            thinking_index: -1,
            next_index: 0,
            failed: false,
            closed: false,
            message_id: String::new(),
            model: String::new(),
            stop_reason: String::new(),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: None,
            input_estimate: 0,
            output_chars: 0,
            tool_calls: BTreeMap::new(),
            tool_slot_by_index: BTreeMap::new(),
            tool_slot_by_id: BTreeMap::new(),
            next_tool_slot: 0,
        }
    }
}

impl StreamState {
    pub fn new() -> Self {
        Self::default()
    }
}

// ---- small nlohmann-flavoured accessors -----------------------------------

/// A string field, or "" if the field is absent, the wrong type, or `object`
/// is not a JSON object at all (mirrors the C++ `Field` helper).
fn field(object: &Value, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// An integer field, or `fallback` if absent/wrong type (mirrors `Count`).
fn count(object: &Value, key: &str, fallback: i32) -> i32 {
    object
        .get(key)
        .and_then(Value::as_i64)
        .map(|v| v as i32)
        .unwrap_or(fallback)
}

/// What a text or document block says. Chat completions has no part for a
/// document: a plain-text one is its text, and any other (Claude Code's Read
/// tool returns a PDF as one) is a note saying it was omitted, so the model is
/// not left to guess at a file it was told was read. None for other blocks.
fn block_text(block: &Value) -> Option<String> {
    match field(block, "type").as_str() {
        "text" => Some(field(block, "text")),
        "document" => {
            let source = block.get("source").unwrap_or(&Value::Null);
            let text = match field(source, "type").as_str() {
                "text" => field(source, "data"),
                "content" if has_image(&source["content"]) => format!(
                    "{}\n[images in this document omitted]",
                    flatten_content(&source["content"])
                ),
                "content" => flatten_content(&source["content"]),
                _ => "[document omitted: this model does not take PDF input]".to_string(),
            };
            Some(format!("\n{text}\n"))
        }
        _ => None,
    }
}

/// A string, or the concatenation of what an array's blocks say
/// (`block_text`); drops anything else (images, etc.).
fn flatten_content(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(arr) = content.as_array() else {
        return String::new();
    };
    arr.iter().filter_map(block_text).collect()
}

/// An Anthropic image block as an OpenAI `image_url` part: a data URL for a
/// base64 source (its `media_type` and `data`), the URL itself for a url
/// source; None for any other source, which `image_source_problem` refuses
/// before a request is translated.
fn image_part(block: &Value) -> Option<Value> {
    let source = block.get("source")?;
    let url = match field(source, "type").as_str() {
        "base64" => {
            let (media_type, data) = (field(source, "media_type"), field(source, "data"));
            if media_type.is_empty() || data.is_empty() {
                return None;
            }
            format!("data:{media_type};base64,{data}")
        }
        "url" => field(source, "url"),
        _ => return None,
    };
    if url.is_empty() {
        return None;
    }
    Some(json!({"type": "image_url", "image_url": {"url": url}}))
}

/// True when `content` is a block array holding an image block.
fn has_image(content: &Value) -> bool {
    content
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|block| field(block, "type") == "image"))
}

/// An OpenAI message's `content` for `content`: the flattened text, exactly
/// as before images existed, when it holds no image; otherwise its text and
/// image blocks as OpenAI content parts, in order (tool_use and tool_result
/// blocks are carried elsewhere).
fn message_content(content: &Value) -> Value {
    if !has_image(content) {
        return json!(flatten_content(content));
    }
    let parts: Vec<Value> = content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| match field(block, "type").as_str() {
            "image" => image_part(block),
            _ => block_text(block).map(|text| json!({"type": "text", "text": text})),
        })
        .collect();
    Value::Array(parts)
}

/// Every image block in `anthropic`'s messages: at the top of a turn's content
/// (pasted) or inside a tool result (how Claude Code's Read tool returns a
/// picture), each with whether it sits at the top of the latest user turn.
fn image_blocks(anthropic: &Value) -> Vec<(&Value, bool)> {
    let messages: Vec<&Value> = anthropic
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let latest_user = messages
        .iter()
        .rposition(|m| m.is_object() && matches!(field(m, "role").as_str(), "user" | ""));
    let mut images = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        for block in message
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match field(block, "type").as_str() {
                "image" => images.push((block, Some(index) == latest_user)),
                "tool_result" => images.extend(
                    block
                        .get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter(|inner| field(inner, "type") == "image")
                        .map(|inner| (inner, false)),
                ),
                _ => {}
            }
        }
    }
    images
}

/// The images the person just pasted (at the top of the latest user turn),
/// each as its source's data or URL: what a model that takes no images refuses
/// (`pasted_image_refusal`). Every other image, in a tool result or earlier
/// history, is `without_images`' note instead, so a session whose history
/// holds a picture can go on.
pub fn pasted_images(anthropic: &Value) -> Vec<String> {
    image_blocks(anthropic)
        .into_iter()
        .filter(|(_, pasted_now)| *pasted_now)
        .map(|(block, _)| {
            let source = block.get("source").cloned().unwrap_or(Value::Null);
            let data = field(&source, "data");
            if data.is_empty() {
                field(&source, "url")
            } else {
                data
            }
        })
        .collect()
}

/// The latest user turn's top-level blocks as what a person sees of them: each
/// text, each image's data or URL, and the type of anything else; what a
/// resend of the same turn shares and a turn the person has added to does not
/// (fields such as `cache_control` left out).
pub fn latest_turn_shape(anthropic: &Value) -> Vec<String> {
    let messages: Vec<&Value> = anthropic
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let Some(latest) = messages
        .iter()
        .rev()
        .find(|m| m.is_object() && matches!(field(m, "role").as_str(), "user" | ""))
    else {
        return Vec::new();
    };
    let content = latest.get("content").cloned().unwrap_or(Value::Null);
    let Some(blocks) = content.as_array() else {
        return vec![format!("text:{}", flatten_content(&content))];
    };
    blocks
        .iter()
        .map(|block| match field(block, "type").as_str() {
            "text" => format!("text:{}", field(block, "text")),
            "image" => {
                let source = block.get("source").cloned().unwrap_or(Value::Null);
                format!("image:{}{}", field(&source, "data"), field(&source, "url"))
            }
            other => other.to_string(),
        })
        .collect()
}

/// The refusal of a pasted image for `model`, in the gateway's words.
pub fn pasted_image_refusal(model: &str) -> String {
    format!("{model} does not take image input. Send text only.")
}

/// `anthropic` with every image block (pasted in an earlier turn, or in any
/// tool result) replaced by a text note saying it was omitted for `model`, for
/// a model that takes no images. Unchanged when it holds none.
pub fn without_images(anthropic: Value, model: &str) -> Value {
    let mut copy = anthropic;
    let note = json!({"type": "text", "text": format!("[image omitted: {model} does not take image input]")});
    let replace = |blocks: &mut Vec<Value>| {
        for block in blocks.iter_mut() {
            if field(block, "type") == "image" {
                *block = note.clone();
            }
        }
    };
    if let Some(messages) = copy.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                replace(blocks);
                for block in blocks.iter_mut() {
                    if field(block, "type") == "tool_result" {
                        if let Some(inner) = block.get_mut("content").and_then(Value::as_array_mut)
                        {
                            replace(inner);
                        }
                    }
                }
            }
        }
    }
    copy
}

/// Hosted vision models accept at most this many images in one request. The
/// request is the whole session, so pictures pasted in earlier turns count.
/// MiMo never reaches this: it takes no images, and those are refused or noted
/// before the request is sent.
pub const MAX_IMAGES_PER_REQUEST: usize = 8;

/// Drop the oldest images that are not in the latest user turn until the
/// request holds at most `limit` images. The pictures in the message being
/// sent stay. A turn that itself has more than `limit` images is left alone.
pub fn within_image_limit(mut anthropic: Value, limit: usize) -> Value {
    let Some(messages) = anthropic.get("messages").and_then(Value::as_array) else {
        return anthropic;
    };
    let latest_user = messages
        .iter()
        .rposition(|message| matches!(field(message, "role").as_str(), "user" | ""));
    let mut images = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for (block_index, block) in blocks.iter().enumerate() {
            if field(block, "type") == "image" {
                images.push((
                    message_index,
                    block_index,
                    None,
                    Some(message_index) == latest_user,
                ));
            }
            if field(block, "type") == "tool_result" {
                if let Some(inner) = block.get("content").and_then(Value::as_array) {
                    for (inner_index, inner_block) in inner.iter().enumerate() {
                        if field(inner_block, "type") == "image" {
                            images.push((message_index, block_index, Some(inner_index), false));
                        }
                    }
                }
            }
        }
    }
    let current = images.iter().filter(|image| image.3).count();
    if images.len() <= limit || current > limit {
        return anthropic;
    }
    let drop_old = images.iter().filter(|image| !image.3).count() - (limit - current);
    let drop: Vec<_> = images
        .into_iter()
        .filter(|image| !image.3)
        .take(drop_old)
        .collect();
    let note = json!({
        "type": "text",
        "text": "[earlier image omitted: this model takes at most 8 images in one request]"
    });
    let messages = anthropic
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .expect("messages");
    for (message_index, block_index, inner_index, _) in drop {
        let blocks = messages[message_index]
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .expect("content");
        if let Some(inner_index) = inner_index {
            blocks[block_index]
                .get_mut("content")
                .and_then(Value::as_array_mut)
                .expect("tool result")[inner_index] = note.clone();
        } else {
            blocks[block_index] = note.clone();
        }
    }
    anthropic
}

/// An OpenAI chat body with the oldest images that are not in the latest user
/// message removed until at most `limit` images remain. The pictures in the
/// message being sent stay. A message that itself has more than `limit`
/// images is left alone.
pub fn within_openai_image_limit(mut body: Value, limit: usize) -> Value {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return body;
    };
    let latest_user = messages
        .iter()
        .rposition(|message| field(message, "role") == "user");
    let mut images = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        let Some(parts) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for (part_index, part) in parts.iter().enumerate() {
            if matches!(field(part, "type").as_str(), "image_url" | "image") {
                images.push((
                    message_index,
                    part_index,
                    Some(message_index) == latest_user,
                ));
            }
        }
    }
    let current = images.iter().filter(|image| image.2).count();
    if images.len() <= limit || current > limit {
        return body;
    }
    let drop_old = images.iter().filter(|image| !image.2).count() - (limit - current);
    let drop: Vec<_> = images
        .into_iter()
        .filter(|image| !image.2)
        .take(drop_old)
        .collect();
    let note = json!({
        "type": "text",
        "text": format!("[earlier image omitted: this model takes at most {limit} images in one request]")
    });
    let messages = body
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .expect("messages");
    for (message_index, part_index, _) in drop {
        messages[message_index]
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .expect("content")[part_index] = note.clone();
    }
    body
}

/// MiMo takes no images. Every image part becomes a note so the request is
/// not refused for a picture pasted earlier in the session.
pub fn without_openai_images(mut body: Value) -> Value {
    let note =
        json!({"type": "text", "text": "[image omitted: this model does not take image input]"});
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return body;
    };
    for message in messages {
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut() {
            if matches!(field(part, "type").as_str(), "image_url" | "image") {
                *part = note.clone();
            }
        }
    }
    body
}

/// Why an image in `anthropic` cannot be sent at all, or None: its source is
/// neither base64 (with a media type) nor a url.
pub fn image_source_problem(anthropic: &Value) -> Option<String> {
    image_blocks(anthropic)
        .iter()
        .any(|(block, _)| image_part(block).is_none())
        .then(|| {
            "An image must be sent as base64 data with its media_type, or as a URL.".to_string()
        })
}

/// Best-effort JSON-string -> object parse; an empty object on any failure,
/// same as the C++ (tool_use blocks must always have *some* `input` object).
fn parse_arguments(arguments: &str) -> Value {
    if arguments.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(v) if v.is_object() => v,
        _ => json!({}),
    }
}

fn tools_to_openai(tools: &Value) -> Value {
    let mut out = Vec::new();
    if let Some(arr) = tools.as_array() {
        for tool in arr {
            // Server-side tools (e.g. web_search) have no input_schema and
            // cannot be run through a chat-completions upstream; drop them.
            if !tool.is_object() || tool.get("input_schema").is_none() {
                continue;
            }
            let mut function = serde_json::Map::new();
            function.insert("name".into(), json!(field(tool, "name")));
            function.insert(
                "parameters".into(),
                crate::util::tool_schema::without_null_fields(&tool["input_schema"]),
            );
            if let Some(desc) = tool.get("description").filter(|d| d.is_string()) {
                function.insert("description".into(), desc.clone());
            }
            out.push(json!({"type": "function", "function": Value::Object(function)}));
        }
    }
    Value::Array(out)
}

/// True when `tools` names a server-side `web_search` tool (no
/// `input_schema`) that this upstream cannot actually run.
fn carries_unrunnable_web_search(tools: &Value) -> bool {
    let Some(arr) = tools.as_array() else {
        return false;
    };
    for tool in arr {
        if !tool.is_object() || tool.get("input_schema").is_some() {
            continue;
        }
        let name = field(tool, "name");
        let kind = field(tool, "type");
        if name == "web_search" || kind.starts_with("web_search") {
            return true;
        }
    }
    false
}

const WEB_SEARCH_UNAVAILABLE_NOTE: &str =
    "Web search and browsing are unavailable in this environment: no search tool \
is connected. Do not call a web search tool or claim to have searched the \
web. Answer from your own knowledge; if a task needs current information you \
cannot access, say so plainly.";

fn tool_choice_to_openai(choice: &Value) -> Value {
    if choice.is_string() {
        return choice.clone();
    }
    if !choice.is_object() {
        return Value::Null;
    }
    let kind = field(choice, "type");
    if kind == "auto" || kind == "none" {
        return json!(kind);
    }
    if kind == "any" {
        return json!("required");
    }
    if kind == "tool" {
        return json!({"type": "function", "function": {"name": field(choice, "name")}});
    }
    Value::Null
}

/// Splits one Anthropic turn into the OpenAI messages it maps to: any
/// `tool_result` blocks become separate `role: "tool"` messages first, then a
/// single assistant message carrying text and/or `tool_calls`.
fn append_message(message: &Value, out: &mut Vec<Value>) {
    let role = {
        let r = field(message, "role");
        if r.is_empty() {
            "user".to_string()
        } else {
            r
        }
    };
    let content = message.get("content").cloned().unwrap_or(Value::Null);

    let Some(blocks) = content.as_array() else {
        out.push(json!({"role": role, "content": flatten_content(&content)}));
        return;
    };

    for block in blocks {
        if !block.is_object() || field(block, "type") != "tool_result" {
            continue;
        }
        let inner = block.get("content").cloned().unwrap_or(Value::Null);
        out.push(json!({
            "role": "tool",
            "tool_call_id": field(block, "tool_use_id"),
            "content": message_content(&inner),
        }));
    }

    let mut calls = Vec::new();
    for block in blocks {
        if !block.is_object() || field(block, "type") != "tool_use" {
            continue;
        }
        let input = block.get("input").cloned().unwrap_or(json!({}));
        calls.push(json!({
            "id": field(block, "id"),
            "type": "function",
            "function": {
                "name": field(block, "name"),
                "arguments": crate::io::json::dump(&input),
            },
        }));
    }

    let text = flatten_content(&content);
    if !calls.is_empty() {
        out.push(json!({
            "role": role,
            "content": if text.is_empty() { Value::Null } else { json!(text) },
            "tool_calls": calls,
        }));
        return;
    }
    // A pasted image rides with the turn's text as OpenAI content parts.
    if has_image(&content) {
        out.push(json!({"role": role, "content": message_content(&content)}));
        return;
    }
    if !text.is_empty() {
        out.push(json!({"role": role, "content": text}));
    }
}

/// `max_tokens` stop stays `max_tokens`; a stream with no tool calls keeps its
/// finish reason as-is; anything else with tool calls pending is `tool_use`.
fn stop_with_tools(finish: &str, has_calls: bool) -> String {
    if finish == "max_tokens" || !has_calls {
        finish.to_string()
    } else {
        "tool_use".to_string()
    }
}

fn stop_reason(finish: &str) -> String {
    match finish {
        "length" => "max_tokens".to_string(),
        "tool_calls" => "tool_use".to_string(),
        "" => String::new(),
        _ => "end_turn".to_string(),
    }
}

fn event(name: &str, data: &Value) -> String {
    format!("event: {name}\ndata: {}\n\n", crate::io::json::dump(data))
}

fn estimate_tokens_from_chars(chars: usize) -> i32 {
    if chars == 0 {
        0
    } else {
        chars.div_ceil(4) as i32
    }
}

/// `usage.prompt_tokens_details.cached_tokens`, when upstream sent it.
fn cached_tokens(usage: &Value) -> Option<i32> {
    usage
        .get("prompt_tokens_details")
        .and_then(|details| details.get("cached_tokens"))
        .and_then(Value::as_i64)
        .map(|v| v as i32)
}

/// Anthropic usage from OpenAI counts. Anthropic counts cache reads apart
/// from `input_tokens` while OpenAI's `prompt_tokens` includes them, so the
/// cached part moves to `cache_read_input_tokens` and the total is unchanged.
fn anthropic_usage(prompt: i32, output: i32, cached: Option<i32>) -> Value {
    match cached {
        Some(cached) => {
            let cached = cached.clamp(0, prompt.max(0));
            json!({
                "input_tokens": prompt - cached,
                "output_tokens": output,
                "cache_read_input_tokens": cached,
            })
        }
        None => json!({"input_tokens": prompt, "output_tokens": output}),
    }
}

fn read_stream_usage(usage: &Value, state: &mut StreamState) {
    state.input_tokens = count(usage, "prompt_tokens", state.input_tokens);
    state.output_tokens = count(usage, "completion_tokens", state.output_tokens);
    if let Some(cached) = cached_tokens(usage) {
        state.cached_tokens = Some(cached);
    }
}

fn close_text_block(state: &mut StreamState) -> String {
    if !state.block_open {
        return String::new();
    }
    state.block_open = false;
    event(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": state.text_index}),
    )
}

fn close_thinking_block(state: &mut StreamState) -> String {
    if !state.thinking_open {
        return String::new();
    }
    state.thinking_open = false;
    event(
        "content_block_stop",
        &json!({"type": "content_block_stop", "index": state.thinking_index}),
    )
}

// ---- public API -------------------------------------------------------

/// One Anthropic `/v1/messages` request body translated to OpenAI
/// chat-completions shape for `model`.
pub fn request_to_openai(anthropic: &Value, model: &str) -> Value {
    let mut openai = serde_json::Map::new();
    openai.insert("model".into(), json!(model));

    let streaming = anthropic
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    openai.insert("stream".into(), json!(streaming));
    if streaming {
        openai.insert("stream_options".into(), json!({"include_usage": true}));
    }

    let has_messages = anthropic
        .get("messages")
        .map(Value::is_array)
        .unwrap_or(false);

    // Fold the top-level `system` field and every in-conversation
    // `role: "system"` turn, in order, into one leading system message.
    let mut system = anthropic
        .get("system")
        .map(flatten_content)
        .unwrap_or_default();
    if has_messages {
        for message in anthropic["messages"].as_array().unwrap() {
            if !message.is_object() || field(message, "role") != "system" {
                continue;
            }
            let content = message.get("content").cloned().unwrap_or(Value::Null);
            let text = flatten_content(&content);
            if text.is_empty() {
                continue;
            }
            system = if system.is_empty() {
                text
            } else {
                format!("{system}\n\n{text}")
            };
        }
    }
    if let Some(tools) = anthropic.get("tools") {
        if carries_unrunnable_web_search(tools) {
            system = if system.is_empty() {
                WEB_SEARCH_UNAVAILABLE_NOTE.to_string()
            } else {
                format!("{system}\n\n{WEB_SEARCH_UNAVAILABLE_NOTE}")
            };
        }
    }

    let mut messages: Vec<Value> = Vec::new();
    if !system.is_empty() {
        messages.push(json!({"role": "system", "content": system}));
    }
    if has_messages {
        for message in anthropic["messages"].as_array().unwrap() {
            if !message.is_object() || field(message, "role") == "system" {
                continue;
            }
            append_message(message, &mut messages);
        }
    }
    openai.insert("messages".into(), Value::Array(messages));

    // One limit, copied as is. Anthropic's `max_tokens` counts thinking (its
    // thinking budget must fit inside it), and once InferenceInfra#5737 ships
    // the gateway's does too: a hard total of everything the model generates,
    // with no server allowance on top. `thinking.budget_tokens` has no gateway field and is dropped; only
    // `thinking.type: disabled` crosses, as `reasoning_effort: none`. So a
    // model that thinks by default may spend all of `max_tokens` thinking
    // (deepseek-v4.1-flash was seen at 24,426 of 32,000). Mapping
    // `budget_tokens` onto a `reasoning_effort` level is possible later.
    if let Some(max_tokens) = anthropic.get("max_tokens") {
        openai.insert("max_tokens".into(), max_tokens.clone());
    }

    if let Some(tools) = anthropic.get("tools") {
        let tools_openai = tools_to_openai(tools);
        if !tools_openai.as_array().unwrap().is_empty() {
            openai.insert("tools".into(), tools_openai);
            if let Some(asked) = anthropic.get("tool_choice") {
                let choice = tool_choice_to_openai(asked);
                if !choice.is_null() {
                    openai.insert("tool_choice".into(), choice);
                }
                let serial = if asked.is_object() {
                    asked
                        .get("disable_parallel_tool_use")
                        .and_then(Value::as_bool)
                } else {
                    None
                };
                if serial == Some(true) {
                    openai.insert("parallel_tool_calls".into(), json!(false));
                }
            }
        }
    }

    for (src, dst) in [
        ("temperature", "temperature"),
        ("top_p", "top_p"),
        ("stop_sequences", "stop"),
    ] {
        if let Some(v) = anthropic.get(src) {
            openai.insert(dst.into(), v.clone());
        }
    }
    if let Some(effort) = reasoning_effort(anthropic) {
        openai.insert("reasoning_effort".into(), json!(effort));
    }

    Value::Object(openai)
}

/// The levels the gateway takes as `reasoning_effort`, all of them accepted by
/// every hosted model (checked live): `none` turns reasoning off, and the
/// rest scale it on the models that grade it.
const REASONING_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The `reasoning_effort` an Anthropic request asks for: `none` when thinking
/// is turned off, else the level in `output_config.effort` (what Claude Code
/// and Claude Desktop send from their effort setting). None when the request
/// names neither, which leaves the model at its own default.
fn reasoning_effort(anthropic: &Value) -> Option<&'static str> {
    if anthropic
        .get("thinking")
        .and_then(|thinking| thinking.get("type"))
        .and_then(Value::as_str)
        == Some("disabled")
    {
        return Some("none");
    }
    let asked = anthropic
        .get("output_config")
        .and_then(|config| config.get("effort"))
        .and_then(Value::as_str)?
        .trim()
        .to_ascii_lowercase();
    REASONING_EFFORTS
        .iter()
        .find(|level| **level == asked)
        .copied()
}

fn estimate_content_chars(content: &Value) -> usize {
    if let Some(s) = content.as_str() {
        return s.len();
    }
    let Some(arr) = content.as_array() else {
        return 0;
    };
    let mut chars = 0usize;
    for block in arr {
        if !block.is_object() {
            continue;
        }
        match field(block, "type").as_str() {
            "text" | "document" => chars += block_text(block).map_or(0, |text| text.len()),
            "tool_result" => {
                if let Some(inner) = block.get("content") {
                    chars += estimate_content_chars(inner);
                }
            }
            "tool_use" => {
                if let Some(input) = block.get("input") {
                    chars += crate::io::json::dump(input).len();
                }
            }
            _ => {}
        }
    }
    chars
}

/// A rough (~4 chars/token) estimate of the request's input tokens, used
/// before the real usage is known (`message_start`'s usage block) and as the
/// `count_tokens` answer. Tool definitions count: in a coding session their
/// schemas are often most of the prompt, and the model reads them too.
pub fn estimate_request_tokens(anthropic: &Value) -> i32 {
    let mut chars = anthropic
        .get("system")
        .map(estimate_content_chars)
        .unwrap_or(0);
    if let Some(messages) = anthropic.get("messages").and_then(Value::as_array) {
        for message in messages {
            if !message.is_object() {
                continue;
            }
            let content = message.get("content").cloned().unwrap_or(Value::Null);
            chars += estimate_content_chars(&content);
        }
    }
    if let Some(tools) = anthropic.get("tools").and_then(Value::as_array) {
        chars += tools
            .iter()
            .map(|tool| crate::io::json::dump(tool).len())
            .sum::<usize>();
    }
    estimate_tokens_from_chars(chars)
}

/// A complete (non-streaming) OpenAI chat-completion translated to an
/// Anthropic `/v1/messages` response.
pub fn response_to_anthropic(openai: &Value, model: &str) -> Value {
    let choice = openai
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .cloned()
        .unwrap_or(Value::Null);
    let message = choice
        .get("message")
        .filter(|m| m.is_object())
        .cloned()
        .unwrap_or(json!({}));
    // OpenAI sends `content: null` for a tool-only turn.
    let text = message
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let mut content = Vec::new();
    // The model's reasoning, shown the way Anthropic shows its own. The
    // signature is empty: no upstream here signs its reasoning, and the
    // block is dropped again when Claude Code sends the history back.
    let reasoning = field(&message, "reasoning_content");
    if !reasoning.is_empty() {
        content.push(json!({"type": "thinking", "thinking": reasoning, "signature": ""}));
    }
    if !text.is_empty() {
        content.push(json!({"type": "text", "text": text}));
    }
    let blocks_before_tools = content.len();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            if !call.is_object() {
                continue;
            }
            let function = call
                .get("function")
                .filter(|f| f.is_object())
                .cloned()
                .unwrap_or(json!({}));
            let name = field(&function, "name");
            if name.is_empty() {
                continue;
            }
            content.push(json!({
                "type": "tool_use",
                "id": field(call, "id"),
                "name": name,
                "input": parse_arguments(&field(&function, "arguments")),
            }));
        }
    }
    let tool_called = content.len() > blocks_before_tools;
    if content.is_empty() {
        content.push(json!({"type": "text", "text": ""}));
    }

    let reply_id = field(openai, "id");
    let stop = stop_with_tools(&stop_reason(&field(&choice, "finish_reason")), tool_called);
    let usage = openai
        .get("usage")
        .filter(|u| u.is_object())
        .cloned()
        .unwrap_or(json!({}));

    json!({
        "id": if reply_id.is_empty() { "msg_wally".to_string() } else { reply_id },
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": if stop.is_empty() { Value::Null } else { json!(stop) },
        "stop_sequence": Value::Null,
        "usage": anthropic_usage(
            count(&usage, "prompt_tokens", 0),
            count(&usage, "completion_tokens", 0),
            cached_tokens(&usage),
        ),
    })
}

/// One SSE `data:` frame (already parsed as JSON) from the OpenAI stream,
/// translated to zero or more Anthropic SSE events (as raw `event:`/`data:`
/// text, concatenated). Idempotent once `state.failed` or `state.closed`.
pub fn stream_chunk_to_anthropic(chunk: &Value, state: &mut StreamState) -> String {
    if state.failed || state.closed {
        return String::new();
    }

    let choices_ok =
        chunk.is_object() && chunk.get("choices").map(Value::is_array).unwrap_or(false) && {
            let choices = chunk["choices"].as_array().unwrap();
            choices.is_empty() || choices[0].is_object()
        };
    if !choices_ok {
        return stream_error_to_anthropic(
            state,
            "the model endpoint sent a malformed stream chunk",
        );
    }

    let mut out = String::new();
    if !state.opened {
        state.opened = true;
        state.message_id = {
            let id = field(chunk, "id");
            if id.is_empty() {
                "msg_wally".to_string()
            } else {
                id
            }
        };
        // `state.model` is the caller-resolved/client-requested model (set
        // once, before streaming starts -- see messages.rs's
        // `state.model = effective.clone()`), never the upstream chunk's own
        // "model" field: message_start always echoes back the model the
        // client asked for, matching translate.h's documented contract
        // ("`model` replaces whatever model the caller named"). An upstream
        // reporting its own internal model id (or omitting/nulling the
        // field) must never leak into, or blank out, this response.
        out += &event(
            "message_start",
            &json!({
                "type": "message_start",
                "message": {
                    "id": state.message_id,
                    "type": "message",
                    "role": "assistant",
                    "model": state.model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": {"input_tokens": state.input_estimate, "output_tokens": 0},
                },
            }),
        );
    }

    let choice: Value = chunk
        .get("choices")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| a[0].clone())
        .unwrap_or(Value::Null);

    if let Some(fr) = choice.get("finish_reason") {
        if !fr.is_null() && !fr.is_string() {
            return stream_error_to_anthropic(
                state,
                "the model endpoint sent a malformed finish reason",
            );
        }
    }
    let finish = field(&choice, "finish_reason");

    // A chunk after the stream already carries a finish reason: only benign
    // trailing (empty-delta / usage-only) chunks are allowed past this point.
    if !state.stop_reason.is_empty() && !choice.is_null() {
        let trailing = choice
            .get("delta")
            .filter(|d| d.is_object())
            .cloned()
            .unwrap_or(json!({}));
        let has_content = trailing
            .get("content")
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false)
            || trailing
                .get("tool_calls")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false);
        if has_content {
            return stream_error_to_anthropic(
                state,
                "the model endpoint sent a choice after its finish reason",
            );
        }
        if let Some(usage) = chunk.get("usage").filter(|u| u.is_object()) {
            read_stream_usage(usage, state);
        }
        return out;
    }

    if !finish.is_empty() {
        if !matches!(
            finish.as_str(),
            "stop" | "length" | "tool_calls" | "content_filter" | "function_call"
        ) {
            return stream_error_to_anthropic(
                state,
                "the model endpoint sent an unknown finish reason",
            );
        }
        state.stop_reason = stop_reason(&finish);
    }

    if let Some(usage) = chunk.get("usage").filter(|u| u.is_object()) {
        read_stream_usage(usage, state);
    }

    if let Some(d) = choice.get("delta") {
        if !d.is_null() && !d.is_object() {
            return stream_error_to_anthropic(state, "the model endpoint sent a malformed delta");
        }
    }
    let delta = choice
        .get("delta")
        .filter(|d| d.is_object())
        .cloned()
        .unwrap_or(json!({}));

    if let Some(tc) = delta.get("tool_calls") {
        if !tc.is_null() && !tc.is_array() {
            return stream_error_to_anthropic(
                state,
                "the model endpoint sent malformed tool calls",
            );
        }
    }
    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            if !call.is_object() {
                return stream_error_to_anthropic(
                    state,
                    "the model endpoint sent a malformed tool call",
                );
            }
            let index_val = call.get("index").and_then(Value::as_i64);
            let numbered = index_val.is_some();
            let index = index_val.unwrap_or(0) as i32;
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            let mut slot: i32 = -1;
            if numbered {
                if let Some(&s) = state.tool_slot_by_index.get(&index) {
                    slot = s;
                }
            } else if !id.is_empty() {
                if let Some(&s) = state.tool_slot_by_id.get(&id) {
                    slot = s;
                }
            } else if state.next_tool_slot > 0 {
                // Neither indexed nor named: assume this is still assembling
                // the most recently opened call.
                slot = state.next_tool_slot - 1;
            }
            if slot < 0 {
                slot = state.next_tool_slot;
                state.next_tool_slot += 1;
            }
            if numbered {
                state.tool_slot_by_index.insert(index, slot);
            }
            if !id.is_empty() {
                state.tool_slot_by_id.insert(id.clone(), slot);
            }

            let function = call
                .get("function")
                .filter(|f| f.is_object())
                .cloned()
                .unwrap_or(json!({}));
            let function_bad = call
                .get("function")
                .map(|f| !f.is_object())
                .unwrap_or(false);
            let args_bad = function
                .get("arguments")
                .map(|a| !a.is_string())
                .unwrap_or(false);
            let name_bad = function
                .get("name")
                .map(|n| !n.is_string())
                .unwrap_or(false);
            if function_bad || args_bad || name_bad {
                return stream_error_to_anthropic(
                    state,
                    "the model endpoint sent malformed tool arguments",
                );
            }

            let pending = state.tool_calls.entry(slot).or_default();
            if !id.is_empty() {
                pending.id = id;
            }
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                pending.name = name.to_string();
            }
            if let Some(args) = function.get("arguments").and_then(Value::as_str) {
                pending.arguments.push_str(args);
                state.output_chars += args.len() as i32;
            }
        }
    }

    // Reasoning streams as a thinking block, the way Anthropic streams its
    // own. Blocks never overlap: a thinking delta closes an open text block,
    // and text closes an open thinking block, each opening at the next index.
    // The signature is empty; see response_to_anthropic.
    if let Some(reasoning) = delta
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
    {
        state.output_chars += reasoning.len() as i32;
        out += &close_text_block(state);
        if !state.thinking_open {
            state.thinking_open = true;
            state.thinking_index = state.next_index;
            state.next_index += 1;
            out += &event(
                "content_block_start",
                &json!({
                    "type": "content_block_start",
                    "index": state.thinking_index,
                    "content_block": {"type": "thinking", "thinking": "", "signature": ""},
                }),
            );
        }
        out += &event(
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": state.thinking_index,
                "delta": {"type": "thinking_delta", "thinking": reasoning},
            }),
        );
    }

    let text = delta
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if text.is_empty() {
        return out;
    }
    state.output_chars += text.len() as i32;

    out += &close_thinking_block(state);
    if !state.block_open {
        state.block_open = true;
        state.text_index = state.next_index;
        state.next_index += 1;
        out += &event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": state.text_index,
                "content_block": {"type": "text", "text": ""},
            }),
        );
    }
    out += &event(
        "content_block_delta",
        &json!({
            "type": "content_block_delta",
            "index": state.text_index,
            "delta": {"type": "text_delta", "text": text},
        }),
    );
    out
}

/// Marks the stream failed and emits a single `event: error`. Idempotent.
pub fn stream_error_to_anthropic(state: &mut StreamState, message: &str) -> String {
    if state.failed || state.closed {
        return String::new();
    }
    state.failed = true;
    format!(
        "event: error\ndata: {}\n\n",
        error_body("api_error", message)
    )
}

/// The upstream stream ended (transport EOF / `[DONE]`): closes the open text
/// block, emits any assembled tool_use blocks, then `message_delta` +
/// `message_stop`. Idempotent; an incomplete/invalid tool call fails the
/// *whole* close (nothing partial is ever emitted).
pub fn stream_close_to_anthropic(state: &mut StreamState) -> String {
    if state.failed || state.closed {
        return String::new();
    }
    if !state.opened || state.stop_reason.is_empty() {
        return stream_error_to_anthropic(
            state,
            "the model endpoint ended its stream before a finish reason",
        );
    }
    for call in state.tool_calls.values() {
        let parsed = serde_json::from_str::<Value>(&call.arguments).ok();
        let is_object = parsed.as_ref().map(Value::is_object).unwrap_or(false);
        if call.name.is_empty() || !is_object {
            return stream_error_to_anthropic(
                state,
                "the model endpoint returned incomplete tool arguments",
            );
        }
    }

    state.closed = true;
    let mut out = close_thinking_block(state);
    out += &close_text_block(state);

    let mut index = state.next_index;
    let mut emitted_tool_block = false;
    for (slot, call) in state.tool_calls.iter() {
        emitted_tool_block = true;
        let id = if call.id.is_empty() {
            format!("tool_{slot}")
        } else {
            call.id.clone()
        };
        out += &event(
            "content_block_start",
            &json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {"type": "tool_use", "id": id, "name": call.name, "input": {}},
            }),
        );
        out += &event(
            "content_block_delta",
            &json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type": "input_json_delta", "partial_json": call.arguments},
            }),
        );
        out += &event(
            "content_block_stop",
            &json!({"type": "content_block_stop", "index": index}),
        );
        index += 1;
    }

    let stop = stop_with_tools(&state.stop_reason, emitted_tool_block);
    let input_final = if state.input_tokens > 0 {
        state.input_tokens
    } else {
        state.input_estimate
    };
    let output_final = if state.output_tokens > 0 {
        state.output_tokens
    } else {
        estimate_tokens_from_chars(state.output_chars.max(0) as usize)
    };
    out += &event(
        "message_delta",
        &json!({
            "type": "message_delta",
            "delta": {"stop_reason": stop, "stop_sequence": Value::Null},
            "usage": anthropic_usage(input_final, output_final, state.cached_tokens),
        }),
    );
    out += &event("message_stop", &json!({"type": "message_stop"}));
    out
}

pub fn error_body(kind: &str, message: &str) -> String {
    crate::io::json::dump(&json!({"type": "error", "error": {"type": kind, "message": message}}))
}

/// `payload.error` translated to `(type, message)`, or `None` if `payload`
/// carries no error at all (a normal 2xx body).
pub fn payload_error(payload: &Value) -> Option<(String, String)> {
    if !payload.is_object() {
        return None;
    }
    let error = payload.get("error")?;
    if error.is_null() {
        return None;
    }
    let mut text = if error.is_object() {
        field(error, "message")
    } else {
        crate::io::json::dump(error)
    };
    if text.is_empty() {
        text = "the model endpoint reported an error it did not describe".to_string();
    }
    let kind =
        if text.contains("RESOURCE_EXHAUSTED") || text.contains("exceeded your current quota") {
            "rate_limit_error"
        } else {
            "api_error"
        };
    Some((kind.to_string(), text))
}

fn error_type_for_status(status: i32) -> String {
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        400 | 404 | 413 | 422 => "invalid_request_error",
        429 => "rate_limit_error",
        _ => "api_error",
    }
    .to_string()
}

fn trim_ascii_ws(s: &str) -> &str {
    s.trim_matches(|c| c == ' ' || c == '\t' || c == '\r' || c == '\n')
}

/// What `upstream_failure` produced.
pub enum UpstreamFailureBody {
    /// The normal case: a well-formed `(type, message)` pair.
    Translated(String, String),
    /// The C++ side (`trimmed.substr(0, 1000)`, a raw byte count with no
    /// UTF-8 awareness) can cut a multi-byte sequence in half, leaving
    /// invalid UTF-8 in `message` before it ever reaches
    /// `translate::ErrorBody`'s `Json{...}.dump()`. nlohmann's *default*
    /// (strict) `error_handler_t` rejects that by throwing `type_error.316`
    /// -- and since a truncation of an already-valid string can only ever
    /// end mid-sequence (never contain a genuinely wrong byte earlier), it
    /// is specifically nlohmann's "incomplete UTF-8 string" form of that
    /// throw (`json.hpp`'s `dump_escaped`, the `state != UTF8_ACCEPT` branch
    /// after its decode loop ends). The payload here is that exact message,
    /// matching `std::exception::what()`. `HandleNonStreaming` /
    /// `HandleStreaming` call this with no local try/catch of their own, so
    /// the throw unwinds to the `catch` wrapped directly around them in the
    /// `POST /v1/messages` handler (`messages.cpp:664-680`), which sets
    /// `response.status = 500` and re-wraps `error.what()` as a fresh
    /// (always-ASCII, so never re-throwing) `api_error` body -- a Rust
    /// `String` can never hold invalid UTF-8 in the first place, so this
    /// variant names the C++ outcome instead of attempting to construct one.
    MalformedUtf8Truncation(String),
}

/// A failed (non-2xx, or transport-level `status == 0`) upstream reply
/// translated to `(type, message)`, trying the JSON error body first, then
/// the raw body (capped at the C++ side's 1000 *bytes*, not 1000 Unicode
/// scalars), then a generic status-line note.
pub fn upstream_failure(status: i32, body: &str) -> UpstreamFailureBody {
    let mut extracted = String::new();
    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
        if let Some((_, message)) = payload_error(&parsed) {
            extracted = message;
        }
    }
    if extracted.is_empty() {
        let trimmed = trim_ascii_ws(body);
        if !trimmed.is_empty() {
            let bytes = trimmed.as_bytes();
            let cut = bytes.len().min(1000);
            extracted = match std::str::from_utf8(&bytes[..cut]) {
                Ok(s) => s.to_string(),
                Err(_) => {
                    // `bytes[..cut]` is a prefix of the already-valid
                    // `trimmed.as_bytes()`, so the only way this can fail is
                    // the cut landing mid-sequence -- nlohmann's "incomplete
                    // UTF-8 string" throw, whose message names only the
                    // slice's last byte (`s.back()`), not the whole invalid
                    // tail.
                    let last = bytes[cut - 1];
                    return UpstreamFailureBody::MalformedUtf8Truncation(format!(
                        "[json.exception.type_error.316] incomplete UTF-8 string; last byte: 0x{last:02X}"
                    ));
                }
            };
        } else if status != 0 {
            extracted = format!("the model endpoint returned status {status}");
        } else {
            extracted = "the model endpoint did not answer".to_string();
        }
    }
    let kind = if status == 0 {
        "api_error".to_string()
    } else {
        error_type_for_status(status)
    };
    UpstreamFailureBody::Translated(kind, extracted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definitions_reach_the_estimate() {
        let bare = json!({"messages": [{"role": "user", "content": "hi"}]});
        let mut with_tool = bare.clone();
        with_tool["tools"] = json!([{
            "name": "edit",
            "description": "Replace a string in a file with another string, exactly once.",
            "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}},
        }]);
        assert!(estimate_request_tokens(&with_tool) > estimate_request_tokens(&bare) + 20);
    }

    #[test]
    fn estimate_request_tokens_empty() {
        assert_eq!(estimate_request_tokens(&json!({})), 0);
    }

    /// A text-only Claude Code turn: system blocks, user text, an assistant
    /// tool call, a tool result in both string and block form. Pinned against
    /// the translation before image input existed, so a request carrying no
    /// image reaches the gateway byte for byte as it did.
    #[test]
    fn a_text_only_request_translates_byte_for_byte_as_before_images() {
        let request = json!({
            "model": "glm-5.3-flash",
            "max_tokens": 1024,
            "stream": true,
            "system": [{"type": "text", "text": "You are Claude Code."}, {"type": "text", "text": "Be brief."}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "list the files"}, {"type": "text", "text": " please"}]},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Listing."},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": "a.txt\nb.txt"},
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": [{"type": "text", "text": "ok"}]},
                    {"type": "text", "text": "now read a.txt"}
                ]},
                {"role": "user", "content": "plain string turn"}
            ],
            "tools": [{"name": "Bash", "description": "run", "input_schema": {"type": "object"}}]
        });
        let expected = r#"{"max_tokens":1024,"messages":[{"content":"You are Claude Code.Be brief.","role":"system"},{"content":"list the files please","role":"user"},{"content":"Listing.","role":"assistant","tool_calls":[{"function":{"arguments":"{\"command\":\"ls\"}","name":"Bash"},"id":"toolu_1","type":"function"}]},{"content":"a.txt\nb.txt","role":"tool","tool_call_id":"toolu_1"},{"content":"ok","role":"tool","tool_call_id":"toolu_2"},{"content":"now read a.txt","role":"user"},{"content":"plain string turn","role":"user"}],"model":"glm-5.3-flash","stream":true,"stream_options":{"include_usage":true},"tools":[{"function":{"description":"run","name":"Bash","parameters":{"type":"object"}},"type":"function"}]}"#;
        assert_eq!(
            request_to_openai(&request, "glm-5.3-flash").to_string(),
            expected
        );
    }

    const PNG: &str = "iVBORw0KGgo=";

    fn png_block() -> Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": PNG}})
    }

    /// Claude Code's Read tool returns a picture as an image block inside the
    /// tool result; it reaches the gateway as an image_url part in the tool
    /// message, beside any text, in order.
    #[test]
    fn a_tool_results_image_becomes_an_image_url_part() {
        let request = json!({"messages": [
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "red.png"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "text", "text": "red.png:"}, png_block()
            ]}]}
        ]});
        let messages = &request_to_openai(&request, "glm-5.3-flash")["messages"];
        assert_eq!(messages[1]["role"], "tool");
        assert_eq!(
            messages[1]["content"],
            json!([
                {"type": "text", "text": "red.png:"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}}
            ])
        );
    }

    /// A pasted image rides with its turn's text; a url source stays a URL.
    #[test]
    fn a_user_turns_images_become_image_url_parts_with_its_text() {
        let request = json!({"messages": [{"role": "user", "content": [
            {"type": "text", "text": "what colour?"},
            png_block(),
            {"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}}
        ]}]});
        assert_eq!(
            request_to_openai(&request, "m")["messages"][0]["content"],
            json!([
                {"type": "text", "text": "what colour?"},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{PNG}")}},
                {"type": "image_url", "image_url": {"url": "https://example.test/a.png"}}
            ])
        );
    }

    /// Claude Code's Read tool returns a PDF as "PDF file read: ..." and a
    /// document block. The model is told the PDF did not come with it, in a
    /// tool result, beside a picture and in a turn that is only the PDF;
    /// a plain-text document is its text.
    #[test]
    fn a_document_reaches_the_model_as_its_text_or_a_note() {
        let pdf = json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0xLjQK"}});
        let txt = json!({"type": "document", "title": "a.txt", "source": {"type": "text", "media_type": "text/plain", "data": "total: 42"}});
        let blocks = json!({"type": "document", "source": {"type": "content", "content": [{"type": "text", "text": "tax: 7"}]}});
        let request = json!({"messages": [
            {"role": "user", "content": [txt, blocks, {"type": "text", "text": "what is the total?"}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [
                {"type": "text", "text": "PDF file read: a.pdf (9 bytes)"}, pdf.clone()
            ]}]},
            {"role": "user", "content": [{"type": "text", "text": "and this?"}, png_block(), pdf.clone()]},
            {"role": "user", "content": [pdf]}
        ]});
        let note = "\n[document omitted: this model does not take PDF input]\n";
        let messages = &request_to_openai(&request, "glm-5.3-flash")["messages"];
        assert_eq!(
            messages[0]["content"],
            "\ntotal: 42\n\ntax: 7\nwhat is the total?"
        );
        assert_eq!(
            messages[1]["content"],
            format!("PDF file read: a.pdf (9 bytes){note}")
        );
        assert_eq!(
            messages[2]["content"][2],
            json!({"type": "text", "text": note})
        );
        assert_eq!(messages[3], json!({"role": "user", "content": note}));
        assert_eq!(
            estimate_request_tokens(&json!({"messages": [request["messages"][3]]})),
            estimate_tokens_from_chars(note.len())
        );
        let mixed = json!({"type": "document", "source": {"type": "content", "content": [{"type": "text", "text": "tax: 7"}, png_block()]}});
        assert_eq!(
            message_content(&json!([mixed])),
            "\ntax: 7\n[images in this document omitted]\n"
        );
    }

    /// For a model that takes no images, only an image pasted in the latest
    /// user turn is refused, in the gateway's words; a tool result's image
    /// (Claude Code's Read) and one pasted earlier are not.
    #[test]
    fn only_an_image_pasted_in_the_latest_turn_is_refused() {
        let pasted_now = json!({"messages": [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello"},
            {"role": "user", "content": [{"type": "text", "text": "what is this?"}, png_block()]}
        ]});
        assert_eq!(pasted_images(&pasted_now), [PNG]);
        assert_eq!(
            pasted_image_refusal("mimo-v2.6-pro"),
            "mimo-v2.6-pro does not take image input. Send text only."
        );
        let read = json!({"messages": [{"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [png_block()]}
        ]}]});
        assert!(pasted_images(&read).is_empty());
        let pasted_earlier = json!({"messages": [
            {"role": "user", "content": [png_block()]},
            {"role": "assistant", "content": "I can't see images."},
            {"role": "user", "content": "ok, then list the files"}
        ]});
        assert!(pasted_images(&pasted_earlier).is_empty());
        assert!(
            pasted_images(&json!({"messages": [{"role": "user", "content": "hi"}]})).is_empty()
        );
    }

    /// The session goes on: a tool result's image and an earlier pasted one
    /// become a note the model can read, and nothing else changes.
    #[test]
    fn a_text_only_models_other_images_become_a_note() {
        let note = json!({"type": "text", "text": "[image omitted: mimo-v2.6-pro does not take image input]"});
        let history = json!({"messages": [
            {"role": "user", "content": [{"type": "text", "text": "look"}, png_block()]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "red.png"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": [png_block()]}, {"type": "text", "text": "and now?"}]}
        ]});
        let cleaned = without_images(history.clone(), "mimo-v2.6-pro");
        assert_eq!(
            cleaned["messages"][0]["content"],
            json!([{"type": "text", "text": "look"}, note.clone()])
        );
        assert_eq!(
            cleaned["messages"][2]["content"][0]["content"],
            json!([note])
        );
        assert_eq!(cleaned["messages"][1], history["messages"][1]);
        let text = json!({"messages": [{"role": "user", "content": "hi"}]});
        assert_eq!(without_images(text.clone(), "m"), text);
    }

    /// Eight pictures already in the session do not block the one pasted now.
    /// DeepSeek counts every image in the request, so the oldest earlier one
    /// is left out and the new message's picture stays.
    #[test]
    fn an_earlier_image_makes_room_for_the_one_just_pasted() {
        let mut messages = Vec::new();
        for index in 0..8 {
            messages.push(json!({"role": "user", "content": [png_block()]}));
            messages.push(json!({"role": "assistant", "content": format!("saw {index}")}));
        }
        messages.push(
            json!({"role": "user", "content": [png_block(), {"type": "text", "text": "and this"}]}),
        );
        let trimmed = within_image_limit(json!({"messages": messages}), MAX_IMAGES_PER_REQUEST);
        let turns = trimmed["messages"].as_array().unwrap();
        assert_eq!(turns[0]["content"][0]["type"], "text");
        assert_eq!(turns.last().unwrap()["content"][0]["type"], "image");
        let kept = turns
            .iter()
            .filter(|turn| {
                turn["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| field(block, "type") == "image")
                })
            })
            .count();
        assert_eq!(kept, MAX_IMAGES_PER_REQUEST);
    }

    #[test]
    fn an_openai_session_keeps_the_newest_images() {
        let image = |url: &str| json!({"type": "image_url", "image_url": {"url": url}});
        let mut messages = Vec::new();
        for index in 0..8 {
            messages.push(json!({"role": "user", "content": [image(&format!("old-{index}"))]}));
            messages.push(json!({"role": "assistant", "content": "ok"}));
        }
        messages.push(json!({"role": "user", "content": [image("new")]}));
        let trimmed =
            within_openai_image_limit(json!({"model": "glm-5.3-flash", "messages": messages}), 8);
        let turns = trimmed["messages"].as_array().unwrap();
        assert_eq!(turns[0]["content"][0]["type"], "text");
        assert_eq!(
            turns.last().unwrap()["content"][0]["image_url"]["url"],
            "new"
        );
    }

    #[test]
    fn an_image_source_that_cannot_be_sent_is_named() {
        let file = json!({"messages": [{"role": "user", "content": [
            {"type": "image", "source": {"type": "file", "file_id": "f1"}}
        ]}]});
        assert!(image_source_problem(&file).is_some());
        assert_eq!(
            image_source_problem(
                &json!({"messages": [{"role": "user", "content": [png_block()]}]})
            ),
            None
        );
    }

    #[test]
    fn flatten_content_drops_non_text_blocks() {
        let content = json!([{"type": "text", "text": "hi"}, {"type": "image", "source": {}}]);
        assert_eq!(flatten_content(&content), "hi");
    }

    #[test]
    fn tool_choice_any_becomes_required() {
        assert_eq!(
            tool_choice_to_openai(&json!({"type": "any"})),
            json!("required")
        );
    }

    #[test]
    fn stop_reason_maps_known_values() {
        assert_eq!(stop_reason("length"), "max_tokens");
        assert_eq!(stop_reason("tool_calls"), "tool_use");
        assert_eq!(stop_reason(""), "");
        assert_eq!(stop_reason("stop"), "end_turn");
    }

    #[test]
    fn the_effort_claude_code_asks_for_reaches_the_upstream() {
        let base = json!({"messages": [{"role": "user", "content": "hi"}]});
        let with = |extra: Value| {
            let mut request = base.clone();
            for (key, value) in extra.as_object().unwrap() {
                request[key] = value.clone();
            }
            request_to_openai(&request, "m")
        };
        let adaptive = json!({"type": "adaptive", "display": "omitted"});
        assert_eq!(
            with(json!({"thinking": adaptive, "output_config": {"effort": "low"}}))
                ["reasoning_effort"],
            "low"
        );
        assert_eq!(
            with(json!({"output_config": {"effort": "MAX"}}))["reasoning_effort"],
            "max"
        );
        assert_eq!(
            with(json!({"thinking": {"type": "disabled"}, "output_config": {"effort": "high"}}))
                ["reasoning_effort"],
            "none"
        );
        assert!(with(json!({"output_config": {"effort": "turbo"}}))
            .get("reasoning_effort")
            .is_none());
        assert!(request_to_openai(&base, "m")
            .get("reasoning_effort")
            .is_none());
    }

    /// Anthropic's `max_tokens` already includes thinking (the thinking budget
    /// must fit inside it), which is what the gateway's `max_tokens` means
    /// too, so it crosses 1:1 and is the whole budget. `budget_tokens` has no
    /// gateway field and is not sent, and nothing is added to make room for
    /// thinking: no `max_completion_tokens`, no second limit.
    #[test]
    fn max_tokens_crosses_as_the_whole_budget_and_budget_tokens_is_not_sent() {
        let request = json!({
            "max_tokens": 32_000,
            "thinking": {"type": "enabled", "budget_tokens": 24_000},
            "messages": [{"role": "user", "content": "hi"}],
        });
        let body = request_to_openai(&request, "deepseek-v4.1-flash");
        assert_eq!(body["max_tokens"], 32_000);
        assert!(body.get("max_completion_tokens").is_none(), "{body}");
        assert!(!body.to_string().contains("budget_tokens"), "{body}");
        assert!(body.get("reasoning_effort").is_none(), "{body}");

        // No limit asked, none sent: the gateway applies the model default.
        let unbounded = request_to_openai(
            &json!({"messages": [{"role": "user", "content": "hi"}]}),
            "deepseek-v4.1-flash",
        );
        assert!(unbounded.get("max_tokens").is_none(), "{unbounded}");
    }

    #[test]
    fn upstream_failure_no_status_is_api_error() {
        match upstream_failure(0, "") {
            UpstreamFailureBody::Translated(kind, message) => {
                assert_eq!(kind, "api_error");
                assert_eq!(message, "the model endpoint did not answer");
            }
            UpstreamFailureBody::MalformedUtf8Truncation(_) => {
                panic!("expected a translated body")
            }
        }
    }

    // The C++ side truncates the raw error body at 1000 *bytes*
    // (`std::string::substr(0, 1000)`), not 1000 Unicode scalar values --
    // for multi-byte UTF-8 text those differ by up to 4x.
    #[test]
    fn upstream_failure_truncates_the_raw_body_at_1000_bytes_not_1000_chars() {
        // 400 three-byte CJK characters = 1200 bytes, well past the cap but
        // landing exactly on a character boundary at byte 999 is unlikely by
        // construction here, so pick a body where byte 1000 lands mid
        // character and assert the malformed-cut outcome instead.
        let body = "a".repeat(999) + "\u{4e2d}\u{6587}"; // ASCII pad, then 2 CJK chars (3 bytes each)
        match upstream_failure(500, &body) {
            // Byte 999 is 0xE4, the lead byte of \u{4e2d}'s 3-byte encoding
            // (E4 B8 AD); the cut at byte 1000 keeps only that lead byte, so
            // nlohmann's diagnostic names it as the string's last byte.
            UpstreamFailureBody::MalformedUtf8Truncation(message) => assert_eq!(
                message,
                "[json.exception.type_error.316] incomplete UTF-8 string; last byte: 0xE4"
            ),
            UpstreamFailureBody::Translated(_, message) => {
                panic!(
                    "expected the mid-character cut to be reported as malformed, got: {message:?}"
                )
            }
        }
    }

    #[test]
    fn upstream_failure_truncation_on_a_character_boundary_keeps_exactly_1000_bytes() {
        // 1000 ASCII bytes: the byte cut always lands on a character
        // boundary, so this must still translate normally, at exactly 1000
        // bytes (not fewer, as a Unicode-scalar-based cut of equal count
        // would never differ from byte count for ASCII -- this pins the
        // *byte* semantics explicitly).
        let body = "x".repeat(1500);
        match upstream_failure(500, &body) {
            UpstreamFailureBody::Translated(_, message) => assert_eq!(message.len(), 1000),
            UpstreamFailureBody::MalformedUtf8Truncation(_) => {
                panic!("expected a translated body")
            }
        }
    }

    // message_start must echo the caller's resolved model
    // (state.model, set by the caller before streaming starts), never the
    // upstream chunk's own "model" field -- an internal upstream id (or a
    // missing/null field) must not leak into, or blank out, the response.
    #[test]
    fn message_start_keeps_the_callers_model_not_the_upstream_chunks() {
        let mut state = StreamState::new();
        state.model = "claude-3-5-sonnet-20241022".to_string();
        let chunk = json!({
            "id": "chatcmpl-1",
            "model": "glm-4-9b-chat",
            "choices": [{"index": 0, "delta": {"role": "assistant"}}],
        });
        let out = stream_chunk_to_anthropic(&chunk, &mut state);
        assert!(out.contains("\"model\":\"claude-3-5-sonnet-20241022\""));
        assert!(!out.contains("glm-4-9b-chat"));
        assert_eq!(state.model, "claude-3-5-sonnet-20241022");
    }

    #[test]
    fn message_start_keeps_the_callers_model_when_upstream_omits_it() {
        let mut state = StreamState::new();
        state.model = "claude-3-5-sonnet-20241022".to_string();
        let chunk = json!({
            "id": "chatcmpl-1",
            "model": Value::Null,
            "choices": [{"index": 0, "delta": {"role": "assistant"}}],
        });
        let out = stream_chunk_to_anthropic(&chunk, &mut state);
        assert!(out.contains("\"model\":\"claude-3-5-sonnet-20241022\""));
        assert_eq!(state.model, "claude-3-5-sonnet-20241022");
    }

    fn chunk(delta: Value, finish: Value) -> Value {
        json!({"id": "c1", "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    }

    fn streamed(chunks: &[Value]) -> String {
        let mut state = StreamState::new();
        state.model = "m".to_string();
        let mut out = String::new();
        for c in chunks {
            out += &stream_chunk_to_anthropic(c, &mut state);
        }
        out + &stream_close_to_anthropic(&mut state)
    }

    /// The SSE stream as (event type, index, block or delta type) rows.
    fn shape(sse: &str) -> Vec<(String, i64, String)> {
        sse.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str::<Value>(data).unwrap())
            .map(|e| {
                let kind = e["content_block"]["type"]
                    .as_str()
                    .or(e["delta"]["type"].as_str())
                    .unwrap_or("")
                    .to_string();
                (
                    e["type"].as_str().unwrap().to_string(),
                    e["index"].as_i64().unwrap_or(-1),
                    kind,
                )
            })
            .collect()
    }

    fn row(event: &str, index: i64, kind: &str) -> (String, i64, String) {
        (event.to_string(), index, kind.to_string())
    }

    #[test]
    fn reasoning_then_text_streams_a_thinking_block_then_a_text_block() {
        let out = streamed(&[
            chunk(json!({"reasoning_content": "let me "}), Value::Null),
            chunk(json!({"reasoning_content": "check"}), Value::Null),
            chunk(json!({"content": "51"}), json!("stop")),
        ]);
        let rows = shape(&out);
        assert_eq!(
            rows[1..7],
            [
                row("content_block_start", 0, "thinking"),
                row("content_block_delta", 0, "thinking_delta"),
                row("content_block_delta", 0, "thinking_delta"),
                row("content_block_stop", 0, ""),
                row("content_block_start", 1, "text"),
                row("content_block_delta", 1, "text_delta"),
            ]
        );
        assert_eq!(rows[7], row("content_block_stop", 1, ""));
        assert!(out.contains(r#""thinking":"let me ""#));
    }

    #[test]
    fn reasoning_only_closes_the_thinking_block_and_opens_no_text_block() {
        let out = streamed(&[
            chunk(json!({"reasoning_content": "hmm"}), Value::Null),
            chunk(json!({}), json!("length")),
        ]);
        let rows = shape(&out);
        assert!(rows.contains(&row("content_block_stop", 0, "")));
        assert!(!rows.iter().any(|r| r.2 == "text"));
        assert!(out.contains(r#""stop_reason":"max_tokens""#));
    }

    #[test]
    fn non_streaming_reasoning_becomes_a_thinking_block_before_the_text() {
        let reply = response_to_anthropic(
            &json!({"choices": [{"message": {"reasoning_content": "think", "content": "51"}, "finish_reason": "stop"}]}),
            "m",
        );
        assert_eq!(
            reply["content"],
            json!([
                {"type": "thinking", "thinking": "think", "signature": ""},
                {"type": "text", "text": "51"},
            ])
        );
        assert_eq!(reply["stop_reason"], json!("end_turn"));
    }

    #[test]
    fn cached_tokens_move_from_input_to_cache_read() {
        let out = streamed(&[
            chunk(json!({"content": "hi"}), json!("stop")),
            json!({"id": "c1", "choices": [], "usage": {"prompt_tokens": 3779, "completion_tokens": 9, "prompt_tokens_details": {"cached_tokens": 3776}}}),
        ]);
        assert!(out.contains(
            r#""usage":{"cache_read_input_tokens":3776,"input_tokens":3,"output_tokens":9}"#
        ));
    }

    #[test]
    fn absent_cached_tokens_leave_usage_as_it_was() {
        let reply = response_to_anthropic(
            &json!({"choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}),
            "m",
        );
        assert_eq!(
            reply["usage"],
            json!({"input_tokens": 10, "output_tokens": 2})
        );
    }

    #[test]
    fn zero_cached_tokens_report_a_zero_cache_read() {
        let reply = response_to_anthropic(
            &json!({"choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 0}}}),
            "m",
        );
        assert_eq!(
            reply["usage"],
            json!({"input_tokens": 10, "output_tokens": 2, "cache_read_input_tokens": 0})
        );
    }
}
