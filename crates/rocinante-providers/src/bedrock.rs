//! Amazon Bedrock Converse API provider
//! (`POST /model/{modelId}/converse-stream`, AWS event stream).
//!
//! Signs in with a Bedrock API key (`AWS_BEARER_TOKEN_BEDROCK`, sent as a
//! bearer token) or with IAM access keys from the environment or the shared
//! credentials file, which sign each request (AWS Signature Version 4). SSO
//! and assumed roles are not supported.
//!
//! The system prompt travels as a top-level `system` list; tool calls are
//! `toolUse` blocks on assistant turns and `toolResult` blocks on user
//! turns. The response is a binary AWS event stream: [`EventStreamDecoder`]
//! cuts it into messages, and [`EventAssembler`] turns their JSON payloads
//! into [`ChatDelta`]s.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Capabilities, ChatDelta, ChatRequest, ChatStream, Message, Provider, ProviderError, Role,
    StopReason, ToolCall, ToolSchema, Usage,
    tokens::{self, TokenCalibrator},
};

/// The environment variable AWS's own tools read a Bedrock API key from.
pub const DEFAULT_KEY_ENV: &str = "AWS_BEARER_TOKEN_BEDROCK";

/// Claude models on Bedrock stop at a small default output unless asked;
/// every current one allows at least this much.
const ANTHROPIC_MAX_TOKENS: u32 = 8192;

/// One event-stream message may not be larger than this (AWS caps them at
/// 16 MiB); a bigger length prefix means the stream is corrupt.
const MAX_FRAME: usize = 16 * 1024 * 1024;

// ------------------------------------------------------------ credentials

/// How a request proves who sent it.
#[derive(Debug, Clone, PartialEq)]
pub enum Credentials {
    /// A Bedrock API key, sent as `Authorization: Bearer …`.
    ApiKey(String),
    /// IAM access keys, which sign each request.
    AccessKeys {
        access_key_id: String,
        secret_access_key: String,
        session_token: Option<String>,
    },
}

/// An environment lookup: `std::env::var` in use, a fake in tests.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

/// The real environment, with empty values treated as unset.
pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Find credentials in the order AWS's own tools use (without SSO or
/// roles): the Bedrock API key in `key_env`; then `AWS_ACCESS_KEY_ID` and
/// `AWS_SECRET_ACCESS_KEY` (with `AWS_SESSION_TOKEN`); then the profile's
/// keys in `~/.aws/credentials` or `~/.aws/config`. The profile is
/// `profile`, else `AWS_PROFILE`, else `default`.
pub fn find_credentials(env: Env, key_env: &str, profile: Option<&str>) -> Option<Credentials> {
    if let Some(key) = env(key_env) {
        return Some(Credentials::ApiKey(key.trim().to_string()));
    }
    if let (Some(id), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return Some(Credentials::AccessKeys {
            access_key_id: id,
            secret_access_key: secret,
            session_token: env("AWS_SESSION_TOKEN"),
        });
    }
    let profile = profile_name(env, profile);
    let from = |section: HashMap<String, String>| {
        let id = section.get("aws_access_key_id")?.clone();
        let secret = section.get("aws_secret_access_key")?.clone();
        Some(Credentials::AccessKeys {
            access_key_id: id,
            secret_access_key: secret,
            session_token: section.get("aws_session_token").cloned(),
        })
    };
    let credentials_file = aws_file(env, "AWS_SHARED_CREDENTIALS_FILE", "credentials");
    if let Some(text) = credentials_file.and_then(|p| std::fs::read_to_string(p).ok())
        && let Some(c) = from(ini_section(&text, &profile))
    {
        return Some(c);
    }
    let config_file = aws_file(env, "AWS_CONFIG_FILE", "config");
    let text = config_file.and_then(|p| std::fs::read_to_string(p).ok())?;
    from(ini_section(&text, &config_section(&profile)))
}

/// The region requests go to: `configured`, else `AWS_REGION`, else
/// `AWS_DEFAULT_REGION`, else the profile's `region` in `~/.aws/config`.
pub fn find_region(env: Env, configured: Option<&str>, profile: Option<&str>) -> Option<String> {
    if let Some(r) = configured.map(str::trim).filter(|r| !r.is_empty()) {
        return Some(r.to_string());
    }
    if let Some(r) = env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")) {
        return Some(r.trim().to_string());
    }
    let profile = profile_name(env, profile);
    let text =
        aws_file(env, "AWS_CONFIG_FILE", "config").and_then(|p| std::fs::read_to_string(p).ok())?;
    ini_section(&text, &config_section(&profile))
        .get("region")
        .cloned()
}

fn profile_name(env: Env, profile: Option<&str>) -> String {
    profile
        .map(str::to_string)
        .or_else(|| env("AWS_PROFILE"))
        .unwrap_or_else(|| "default".to_string())
}

/// `~/.aws/config` names a profile `[profile x]`, except `[default]`.
fn config_section(profile: &str) -> String {
    if profile == "default" {
        "default".to_string()
    } else {
        format!("profile {profile}")
    }
}

/// `override_var`'s path, else `~/.aws/<name>`.
fn aws_file(env: Env, override_var: &str, name: &str) -> Option<std::path::PathBuf> {
    if let Some(path) = env(override_var) {
        return Some(path.into());
    }
    let home = env("HOME").or_else(|| env("USERPROFILE"))?;
    Some(std::path::Path::new(&home).join(".aws").join(name))
}

/// The `key = value` pairs of one `[section]` of an INI file.
fn ini_section(text: &str, section: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = name.trim() == section;
            continue;
        }
        if inside && let Some((k, v)) = line.split_once('=') {
            out.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    out
}

// --------------------------------------------------------- SigV4 signing

/// AWS Signature Version 4, just what one JSON POST needs.
mod sigv4 {
    use super::*;

    pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
        const BLOCK: usize = 64;
        let mut k = [0u8; BLOCK];
        if key.len() > BLOCK {
            k[..32].copy_from_slice(&Sha256::digest(key));
        } else {
            k[..key.len()].copy_from_slice(key);
        }
        let mut inner = Sha256::new();
        let mut outer = Sha256::new();
        inner.update(k.map(|b| b ^ 0x36));
        inner.update(data);
        outer.update(k.map(|b| b ^ 0x5c));
        outer.update(inner.finalize());
        outer.finalize().into()
    }

    pub fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn sha256_hex(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }

    /// Percent-encode everything but unreserved characters (RFC 3986).
    pub fn uri_encode(s: &str, encode_slash: bool) -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                b'/' if !encode_slash => out.push('/'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    }

    /// Services other than S3 sign the path with each segment encoded once
    /// more (so `%3A` in the request is `%253A` in the signature).
    pub fn canonical_uri(path: &str) -> String {
        path.split('/')
            .map(|seg| uri_encode(seg, true))
            .collect::<Vec<_>>()
            .join("/")
    }

    /// `(20150830T123600Z, 20150830)` for a moment in UTC.
    pub fn amz_dates(t: SystemTime) -> (String, String) {
        let secs = t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
        let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
        let s = secs.rem_euclid(86_400);
        let date = format!("{y:04}{m:02}{d:02}");
        let stamp = format!("{date}T{:02}{:02}{:02}Z", s / 3600, s % 3600 / 60, s % 60);
        (stamp, date)
    }

    /// Days since 1970-01-01 to a (year, month, day) civil date.
    fn civil_from_days(z: i64) -> (i64, u32, u32) {
        let z = z + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let y = yoe + era * 400 + i64::from(m <= 2);
        (y, m, d)
    }

    /// One request to sign.
    pub struct Request<'a> {
        pub method: &'a str,
        /// Already in canonical form (see [`canonical_uri`]).
        pub canonical_uri: &'a str,
        /// Already in canonical form (sorted, encoded); empty for none.
        pub canonical_query: &'a str,
        /// Every header to sign, the `host` and `x-amz-date` ones included.
        pub headers: &'a [(&'a str, &'a str)],
        pub payload: &'a [u8],
    }

    /// The `Authorization` header value for `req`.
    pub fn authorization(
        req: &Request,
        access_key_id: &str,
        secret: &str,
        region: &str,
        service: &str,
        amz_date: &str,
    ) -> String {
        let mut headers: Vec<(String, String)> = req
            .headers
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        headers.sort();
        let signed: Vec<&str> = headers.iter().map(|(k, _)| k.as_str()).collect();
        let signed = signed.join(";");
        let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let canonical = format!(
            "{}\n{}\n{}\n{canonical_headers}\n{signed}\n{}",
            req.method,
            req.canonical_uri,
            req.canonical_query,
            sha256_hex(req.payload)
        );
        let date = &amz_date[..8];
        let scope = format!("{date}/{region}/{service}/aws4_request");
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            sha256_hex(canonical.as_bytes())
        );
        let key = signing_key(secret, date, region, service);
        let signature = hex(&hmac_sha256(&key, to_sign.as_bytes()));
        format!(
            "AWS4-HMAC-SHA256 Credential={access_key_id}/{scope}, SignedHeaders={signed}, Signature={signature}"
        )
    }

    pub fn signing_key(secret: &str, date: &str, region: &str, service: &str) -> [u8; 32] {
        let k = hmac_sha256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
        let k = hmac_sha256(&k, region.as_bytes());
        let k = hmac_sha256(&k, service.as_bytes());
        hmac_sha256(&k, b"aws4_request")
    }
}

// ----------------------------------------------------------- event stream

/// CRC-32 (IEEE), as the event stream's checksums use it.
fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    let mut c = !0u32;
    for &b in data {
        c = TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// One event-stream message: its string headers and its payload.
#[derive(Debug, PartialEq)]
struct EventMessage {
    headers: HashMap<String, String>,
    payload: Vec<u8>,
}

impl EventMessage {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", String::as_str)
    }
}

/// Cuts the `application/vnd.amazon.eventstream` byte stream into messages.
/// Each one is: total length, headers length, prelude CRC (4 bytes each,
/// big-endian), headers, payload, message CRC.
#[derive(Default)]
struct EventStreamDecoder {
    buf: Vec<u8>,
}

impl EventStreamDecoder {
    fn push(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// The next whole message, `None` until more bytes arrive.
    fn next_message(&mut self) -> Result<Option<EventMessage>, String> {
        if self.buf.len() < 12 {
            return Ok(None);
        }
        let word = |at: usize| {
            u32::from_be_bytes([
                self.buf[at],
                self.buf[at + 1],
                self.buf[at + 2],
                self.buf[at + 3],
            ])
        };
        let total = word(0) as usize;
        let headers_len = word(4) as usize;
        if crc32(&self.buf[..8]) != word(8) {
            return Err("event stream: bad prelude checksum".into());
        }
        if !(16..=MAX_FRAME).contains(&total) || 12 + headers_len + 4 > total {
            return Err(format!("event stream: bad message length {total}"));
        }
        if self.buf.len() < total {
            return Ok(None);
        }
        let frame: Vec<u8> = self.buf.drain(..total).collect();
        let crc = u32::from_be_bytes([
            frame[total - 4],
            frame[total - 3],
            frame[total - 2],
            frame[total - 1],
        ]);
        if crc32(&frame[..total - 4]) != crc {
            return Err("event stream: bad message checksum".into());
        }
        Ok(Some(EventMessage {
            headers: parse_headers(&frame[12..12 + headers_len])?,
            payload: frame[12 + headers_len..total - 4].to_vec(),
        }))
    }
}

/// Header block: name length (1 byte), name, value type (1 byte), value.
/// Only string values are kept; the others are skipped by their size.
fn parse_headers(mut b: &[u8]) -> Result<HashMap<String, String>, String> {
    let bad = || "event stream: bad header".to_string();
    let mut out = HashMap::new();
    while !b.is_empty() {
        let name_len = *b.first().ok_or_else(bad)? as usize;
        let name = b.get(1..1 + name_len).ok_or_else(bad)?;
        let name = String::from_utf8_lossy(name).into_owned();
        b = &b[1 + name_len..];
        let kind = *b.first().ok_or_else(bad)?;
        b = &b[1..];
        let fixed = match kind {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => {
                let len = b.get(..2).ok_or_else(bad)?;
                let len = u16::from_be_bytes([len[0], len[1]]) as usize;
                let value = b.get(2..2 + len).ok_or_else(bad)?;
                if kind == 7 {
                    out.insert(name, String::from_utf8_lossy(value).into_owned());
                }
                b = &b[2 + len..];
                continue;
            }
            _ => return Err(bad()),
        };
        b = b.get(fixed..).ok_or_else(bad)?;
    }
    Ok(out)
}

// ------------------------------------------------------------ request body

/// A Converse image block; Bedrock takes png, jpeg, gif and webp.
fn image_block(image: &crate::Image) -> Value {
    let format = match image.media_type.as_str() {
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    json!({ "image": { "format": format, "source": { "bytes": image.data } } })
}

fn text_block(text: &str) -> Value {
    json!({ "text": text })
}

/// Bedrock rejects empty text blocks.
fn non_empty(text: &str) -> &str {
    if text.trim().is_empty() {
        "(empty)"
    } else {
        text
    }
}

fn build_body(req: &ChatRequest) -> Value {
    // Converse refuses tool blocks in the history unless tools are offered,
    // so a call without tools (a summary, a review) gets them as plain text.
    let as_text = req.tools.is_empty();
    let mut system = String::new();
    let mut turns: Vec<(&'static str, Vec<Value>)> = Vec::new();
    for msg in &req.messages {
        let (role, blocks) =
            match msg.role {
                Role::System => {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(&msg.content);
                    continue;
                }
                Role::User => {
                    let mut blocks = Vec::new();
                    if !msg.content.trim().is_empty() {
                        blocks.push(text_block(&msg.content));
                    }
                    blocks.extend(msg.images.iter().map(image_block));
                    ("user", blocks)
                }
                Role::Assistant => {
                    let mut blocks = Vec::new();
                    if !msg.content.trim().is_empty() {
                        blocks.push(text_block(&msg.content));
                    }
                    for c in &msg.tool_calls {
                        blocks.push(if as_text {
                        text_block(&format!("[called the {} tool with {}]", c.name, c.arguments))
                    } else {
                        let input = if c.arguments.is_object() {
                            c.arguments.clone()
                        } else {
                            json!({})
                        };
                        json!({ "toolUse": { "toolUseId": c.id, "name": c.name, "input": input } })
                    });
                    }
                    ("assistant", blocks)
                }
                Role::Tool => {
                    if as_text {
                        let mut blocks = vec![text_block(&format!(
                            "[tool result]\n{}",
                            non_empty(&msg.content)
                        ))];
                        blocks.extend(msg.images.iter().map(image_block));
                        ("user", blocks)
                    } else {
                        let mut content = vec![text_block(non_empty(&msg.content))];
                        content.extend(msg.images.iter().map(image_block));
                        let result = json!({ "toolResult": {
                        "toolUseId": msg.tool_call_id.as_deref().unwrap_or(""),
                        "content": content,
                    } });
                        ("user", vec![result])
                    }
                }
            };
        if blocks.is_empty() {
            continue;
        }
        match turns.last_mut() {
            Some((last, existing)) if *last == role => existing.extend(blocks),
            _ => turns.push((role, blocks)),
        }
    }
    // A conversation must open with the user.
    if turns.first().is_some_and(|(role, _)| *role == "assistant") {
        turns.insert(0, ("user", vec![text_block("(continue)")]));
    }
    let messages: Vec<Value> = turns
        .into_iter()
        .map(|(role, content)| json!({ "role": role, "content": content }))
        .collect();

    let mut body = json!({ "messages": messages });
    if !system.is_empty() {
        body["system"] = json!([text_block(&system)]);
    }
    let mut inference = serde_json::Map::new();
    let max_tokens = req.params.max_tokens.or_else(|| {
        req.model
            .contains("anthropic.")
            .then_some(ANTHROPIC_MAX_TOKENS)
    });
    if let Some(n) = max_tokens {
        inference.insert("maxTokens".into(), json!(n));
    }
    if let Some(t) = req.params.temperature {
        inference.insert("temperature".into(), json!(t));
    }
    if let Some(p) = req.params.top_p {
        inference.insert("topP".into(), json!(p));
    }
    if !inference.is_empty() {
        body["inferenceConfig"] = Value::Object(inference);
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({ "toolSpec": {
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": { "json": t.parameters },
                } })
            })
            .collect();
        body["toolConfig"] = json!({ "tools": tools });
    }
    body
}

// --------------------------------------------------------- event assembly

/// A toolUse block whose `input` JSON is still streaming.
struct ToolBlock {
    id: String,
    name: String,
    json: String,
}

/// Feed decoded events in, get [`ChatDelta`]s out.
#[derive(Default)]
struct EventAssembler {
    tool_blocks: HashMap<u64, ToolBlock>,
    usage: Usage,
    stop: Option<StopReason>,
}

impl EventAssembler {
    fn apply(&mut self, message: &EventMessage) -> Result<Vec<ChatDelta>, ProviderError> {
        let payload: Value = if message.payload.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&message.payload)
                .map_err(|e| ProviderError::Wire(format!("bad Bedrock event: {e}")))?
        };
        match message.header(":message-type") {
            "event" => {}
            "exception" => {
                let kind = message.header(":exception-type");
                return Err(ProviderError::Api {
                    status: exception_status(kind),
                    message: format!("{kind}: {}", error_message(&payload)),
                });
            }
            other => {
                return Err(ProviderError::Api {
                    status: 500,
                    message: format!(
                        "{} ({other}): {}",
                        message.header(":error-code"),
                        message.header(":error-message")
                    ),
                });
            }
        }
        let index = payload["contentBlockIndex"].as_u64().unwrap_or(0);
        let mut out = Vec::new();
        match message.header(":event-type") {
            "contentBlockStart" => {
                let tool = &payload["start"]["toolUse"];
                if let (Some(id), Some(name)) = (tool["toolUseId"].as_str(), tool["name"].as_str())
                {
                    self.tool_blocks.insert(
                        index,
                        ToolBlock {
                            id: id.to_string(),
                            name: name.to_string(),
                            json: String::new(),
                        },
                    );
                }
            }
            "contentBlockDelta" => {
                let delta = &payload["delta"];
                if let Some(text) = delta["text"].as_str() {
                    if !text.is_empty() {
                        out.push(ChatDelta::Text(text.to_string()));
                    }
                } else if let Some(input) = delta["toolUse"]["input"].as_str() {
                    if let Some(block) = self.tool_blocks.get_mut(&index) {
                        block.json.push_str(input);
                    }
                } else if let Some(text) = delta["reasoningContent"]["text"].as_str()
                    && !text.is_empty()
                {
                    out.push(ChatDelta::Thinking(text.to_string()));
                }
            }
            "contentBlockStop" => {
                if let Some(block) = self.tool_blocks.remove(&index) {
                    out.push(finish_tool(block));
                }
            }
            "messageStop" => {
                self.stop = Some(match payload["stopReason"].as_str().unwrap_or("") {
                    "end_turn" | "stop_sequence" => StopReason::EndTurn,
                    "tool_use" => StopReason::ToolUse,
                    "max_tokens" => StopReason::MaxTokens,
                    _ => StopReason::Other,
                });
            }
            "metadata" => {
                let usage = &payload["usage"];
                self.usage.prompt_tokens = usage["inputTokens"].as_u64().unwrap_or(0);
                self.usage.completion_tokens = usage["outputTokens"].as_u64().unwrap_or(0);
                out.push(ChatDelta::Usage(self.usage));
            }
            _ => {}
        }
        Ok(out)
    }

    /// The end of the stream: tool calls it left open, then `Done`.
    fn finish(&mut self) -> Vec<ChatDelta> {
        let mut open: Vec<(u64, ToolBlock)> = self.tool_blocks.drain().collect();
        open.sort_by_key(|(i, _)| *i);
        let mut out: Vec<ChatDelta> = open.into_iter().map(|(_, b)| finish_tool(b)).collect();
        out.push(ChatDelta::Done(
            self.stop.take().unwrap_or(StopReason::Other),
        ));
        out
    }
}

fn finish_tool(block: ToolBlock) -> ChatDelta {
    let arguments = match serde_json::from_str(&block.json) {
        Ok(v) => v,
        Err(_) if block.json.trim().is_empty() => json!({}),
        Err(_) => Value::String(block.json),
    };
    ChatDelta::ToolCall(ToolCall {
        id: block.id,
        name: block.name,
        arguments,
    })
}

fn error_message(payload: &Value) -> String {
    payload["message"]
        .as_str()
        .or_else(|| payload["Message"].as_str())
        .map_or_else(|| payload.to_string(), str::to_string)
}

/// The HTTP status an in-stream exception would have had.
fn exception_status(kind: &str) -> u16 {
    match kind {
        "throttlingException" => 429,
        "validationException" => 400,
        "accessDeniedException" => 403,
        "serviceUnavailableException" => 503,
        "modelNotReadyException" => 503,
        _ => 500,
    }
}

// ---------------------------------------------------------------- provider

pub struct BedrockProvider {
    id: String,
    /// `https://bedrock-runtime.<region>.amazonaws.com`, or a configured one.
    endpoint: String,
    region: String,
    key_env: String,
    profile: Option<String>,
    client: reqwest::Client,
    calibrator: Arc<TokenCalibrator>,
}

impl BedrockProvider {
    /// Fails only when no region can be found; credentials are looked up
    /// for each request, so refreshed keys are picked up.
    pub fn new(
        id: impl Into<String>,
        base_url: Option<&str>,
        region: Option<&str>,
        key_env: &str,
        profile: Option<&str>,
    ) -> Result<Self, String> {
        let region = find_region(&process_env, region, profile).ok_or_else(|| {
            "no AWS region for Bedrock: set `region` in its [providers] section, or AWS_REGION"
                .to_string()
        })?;
        let endpoint = match base_url.map(|u| u.trim_end_matches('/')) {
            Some(u) if !u.is_empty() => u.to_string(),
            _ => format!("https://bedrock-runtime.{region}.amazonaws.com"),
        };
        Ok(Self {
            id: id.into(),
            endpoint,
            region,
            key_env: key_env.to_string(),
            profile: profile.map(str::to_string),
            client: reqwest::Client::new(),
            calibrator: Arc::new(TokenCalibrator::default()),
        })
    }

    fn request(
        &self,
        model: &str,
        body: Vec<u8>,
        credentials: Credentials,
        now: SystemTime,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        let path = format!("/model/{}/converse-stream", sigv4::uri_encode(model, true));
        let url = format!("{}{path}", self.endpoint);
        let builder = self
            .client
            .post(&url)
            .header("content-type", "application/json")
            .header("accept", "application/vnd.amazon.eventstream");
        Ok(match credentials {
            Credentials::ApiKey(key) => builder.bearer_auth(key).body(body),
            Credentials::AccessKeys {
                access_key_id,
                secret_access_key,
                session_token,
            } => {
                let parsed = reqwest::Url::parse(&url)
                    .map_err(|e| ProviderError::Wire(format!("bad Bedrock URL {url}: {e}")))?;
                let host = match (parsed.host_str(), parsed.port()) {
                    (Some(h), Some(p)) => format!("{h}:{p}"),
                    (Some(h), None) => h.to_string(),
                    _ => return Err(ProviderError::Wire(format!("bad Bedrock URL {url}"))),
                };
                let (amz_date, _) = sigv4::amz_dates(now);
                let mut headers = vec![
                    ("content-type", "application/json"),
                    ("host", host.as_str()),
                    ("x-amz-date", amz_date.as_str()),
                ];
                if let Some(token) = &session_token {
                    headers.push(("x-amz-security-token", token.as_str()));
                }
                let canonical_uri = sigv4::canonical_uri(parsed.path());
                let authorization = sigv4::authorization(
                    &sigv4::Request {
                        method: "POST",
                        canonical_uri: &canonical_uri,
                        canonical_query: "",
                        headers: &headers,
                        payload: &body,
                    },
                    &access_key_id,
                    &secret_access_key,
                    &self.region,
                    "bedrock",
                    &amz_date,
                );
                let mut builder = builder
                    .header("x-amz-date", &amz_date)
                    .header("authorization", authorization);
                if let Some(token) = session_token {
                    builder = builder.header("x-amz-security-token", token);
                }
                builder.body(body)
            }
        })
    }
}

/// Models on Bedrock that take images. Others get a note in an image's
/// place (Rocinante's image fitting), since Bedrock rejects images for them.
fn model_sees_images(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("anthropic.claude")
        || (m.contains("amazon.nova") && !m.contains("nova-micro"))
        || m.contains("llama3-2-11b")
        || m.contains("llama3-2-90b")
        || m.contains("llama4")
        || m.contains("pixtral")
}

#[async_trait]
impl Provider for BedrockProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn caps(&self) -> Capabilities {
        Capabilities {
            native_tools: true,
            structured_output: false,
            is_local: false,
        }
    }

    async fn chat(&self, req: ChatRequest) -> Result<ChatStream, ProviderError> {
        let credentials = find_credentials(&process_env, &self.key_env, self.profile.as_deref())
            .ok_or_else(|| ProviderError::Api {
                status: 401,
                message: format!(
                    "no AWS credentials for Bedrock: set {} (a Bedrock API key), or \
                     AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, or keys in ~/.aws/credentials",
                    self.key_env
                ),
            })?;
        let body = serde_json::to_vec(&build_body(&req))
            .map_err(|e| ProviderError::Wire(e.to_string()))?;
        let estimate = self.count_tokens(&req.messages, &req.tools);
        tracing::debug!(model = %req.model, estimate, "bedrock converse-stream request");

        let resp = self
            .request(&req.model, body, credentials, SystemTime::now())?
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<Value>(&text)
                .map(|v| error_message(&v))
                .unwrap_or(text);
            return Err(ProviderError::Api {
                status: status.as_u16(),
                message,
            });
        }

        let mut bytes = resp.bytes_stream();
        let calibrator = Arc::clone(&self.calibrator);
        let stream = async_stream::try_stream! {
            let mut decoder = EventStreamDecoder::default();
            let mut asm = EventAssembler::default();
            while let Some(chunk) = bytes.next().await {
                decoder.push(&chunk?);
                while let Some(message) = decoder.next_message().map_err(ProviderError::Wire)? {
                    for delta in asm.apply(&message)? {
                        if let ChatDelta::Usage(u) = &delta {
                            calibrator.observe(estimate, u.prompt_tokens);
                        }
                        yield delta;
                    }
                }
            }
            for delta in asm.finish() {
                yield delta;
            }
        };
        Ok(Box::pin(stream))
    }

    fn count_tokens(&self, messages: &[Message], tools: &[ToolSchema]) -> usize {
        self.calibrator
            .correct(tokens::estimate_messages(messages, tools))
    }

    async fn sees_images(&self, model: &str) -> bool {
        model_sees_images(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GenParams;

    // -------------------------------------------------------- signing

    #[test]
    fn hmac_matches_rfc_4231() {
        let mac = sigv4::hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            sigv4::hex(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    /// AWS's documented example: IAM ListUsers, 2015-08-30 12:36:00 UTC.
    #[test]
    fn sigv4_matches_the_aws_example() {
        let secret = "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY";
        assert_eq!(
            sigv4::hex(&sigv4::signing_key(secret, "20150830", "us-east-1", "iam")),
            "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
        );
        let (stamp, date) =
            sigv4::amz_dates(UNIX_EPOCH + std::time::Duration::from_secs(1_440_938_160));
        assert_eq!(
            (stamp.as_str(), date.as_str()),
            ("20150830T123600Z", "20150830")
        );
        let auth = sigv4::authorization(
            &sigv4::Request {
                method: "GET",
                canonical_uri: "/",
                canonical_query: "Action=ListUsers&Version=2010-05-08",
                headers: &[
                    (
                        "Content-Type",
                        "application/x-www-form-urlencoded; charset=utf-8",
                    ),
                    ("Host", "iam.amazonaws.com"),
                    ("X-Amz-Date", &stamp),
                ],
                payload: b"",
            },
            "AKIDEXAMPLE",
            secret,
            "us-east-1",
            "iam",
            &stamp,
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/iam/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date, \
             Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    #[test]
    fn dates_and_paths() {
        let leap = UNIX_EPOCH + std::time::Duration::from_secs(951_825_599); // 2000-02-29 11:59:59
        assert_eq!(sigv4::amz_dates(leap).0, "20000229T115959Z");
        assert_eq!(sigv4::amz_dates(UNIX_EPOCH).0, "19700101T000000Z");
        // Model IDs carry `:`; the request path encodes it once, the
        // signature twice.
        let path = format!(
            "/model/{}/converse-stream",
            sigv4::uri_encode("us.anthropic.claude-x-v1:0", true)
        );
        assert_eq!(path, "/model/us.anthropic.claude-x-v1%3A0/converse-stream");
        assert_eq!(
            sigv4::canonical_uri(&path),
            "/model/us.anthropic.claude-x-v1%253A0/converse-stream"
        );
    }

    #[test]
    fn signed_requests_carry_date_token_and_signature() {
        let provider = BedrockProvider {
            id: "bedrock".into(),
            endpoint: "https://bedrock-runtime.us-east-1.amazonaws.com".into(),
            region: "us-east-1".into(),
            key_env: DEFAULT_KEY_ENV.into(),
            profile: None,
            client: reqwest::Client::new(),
            calibrator: Arc::new(TokenCalibrator::default()),
        };
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1_440_938_160);
        let keys = Credentials::AccessKeys {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "secret".into(),
            session_token: Some("token".into()),
        };
        let req = provider
            .request("amazon.nova-pro-v1:0", b"{}".to_vec(), keys, now)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            req.url().as_str(),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/amazon.nova-pro-v1%3A0/converse-stream"
        );
        let h = req.headers();
        assert_eq!(h["x-amz-date"], "20150830T123600Z");
        assert_eq!(h["x-amz-security-token"], "token");
        let auth = h["authorization"].to_str().unwrap();
        assert!(
            auth.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/bedrock/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature="
            ),
            "{auth}"
        );

        let keyed = provider
            .request("m", b"{}".to_vec(), Credentials::ApiKey("abc".into()), now)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(keyed.headers()["authorization"], "Bearer abc");
        assert!(keyed.headers().get("x-amz-date").is_none());
    }

    // ---------------------------------------------------- credentials

    fn fake_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn credentials_in_aws_order() {
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join("credentials");
        std::fs::write(
            &creds,
            "[default]\naws_access_key_id = AKIDFILE\naws_secret_access_key = filesecret\n\n\
             [work]\naws_access_key_id=AKIDWORK\naws_secret_access_key=worksecret\naws_session_token=wt\n",
        )
        .unwrap();
        let config = dir.path().join("config");
        std::fs::write(
            &config,
            "[default]\nregion = eu-west-1\n[profile work]\nregion = ap-south-1\n",
        )
        .unwrap();
        let file = creds.to_str().unwrap();
        let cfg = config.to_str().unwrap();

        // The Bedrock API key wins.
        let env = fake_env(&[
            ("AWS_BEARER_TOKEN_BEDROCK", "bedrock-key"),
            ("AWS_ACCESS_KEY_ID", "AKIDENV"),
            ("AWS_SECRET_ACCESS_KEY", "envsecret"),
        ]);
        assert_eq!(
            find_credentials(&env, DEFAULT_KEY_ENV, None),
            Some(Credentials::ApiKey("bedrock-key".into()))
        );
        // Then access keys in the environment.
        let env = fake_env(&[
            ("AWS_ACCESS_KEY_ID", "AKIDENV"),
            ("AWS_SECRET_ACCESS_KEY", "envsecret"),
            ("AWS_SHARED_CREDENTIALS_FILE", file),
        ]);
        assert!(matches!(
            find_credentials(&env, DEFAULT_KEY_ENV, None),
            Some(Credentials::AccessKeys { access_key_id, .. }) if access_key_id == "AKIDENV"
        ));
        // Then the profile in the credentials file.
        let env = fake_env(&[
            ("AWS_SHARED_CREDENTIALS_FILE", file),
            ("AWS_PROFILE", "work"),
        ]);
        assert_eq!(
            find_credentials(&env, DEFAULT_KEY_ENV, None),
            Some(Credentials::AccessKeys {
                access_key_id: "AKIDWORK".into(),
                secret_access_key: "worksecret".into(),
                session_token: Some("wt".into()),
            })
        );
        // The configured profile beats AWS_PROFILE.
        assert!(matches!(
            find_credentials(&env, DEFAULT_KEY_ENV, Some("default")),
            Some(Credentials::AccessKeys { access_key_id, .. }) if access_key_id == "AKIDFILE"
        ));
        // Nothing anywhere.
        assert_eq!(
            find_credentials(&fake_env(&[]), DEFAULT_KEY_ENV, None),
            None
        );

        // Regions: configured, then AWS_REGION, then the profile's.
        let env = fake_env(&[("AWS_CONFIG_FILE", cfg), ("AWS_REGION", "us-west-2")]);
        assert_eq!(
            find_region(&env, Some("us-east-2"), None).as_deref(),
            Some("us-east-2")
        );
        assert_eq!(find_region(&env, None, None).as_deref(), Some("us-west-2"));
        let env = fake_env(&[("AWS_CONFIG_FILE", cfg)]);
        assert_eq!(find_region(&env, None, None).as_deref(), Some("eu-west-1"));
        assert_eq!(
            find_region(&env, None, Some("work")).as_deref(),
            Some("ap-south-1")
        );
        assert_eq!(find_region(&fake_env(&[]), None, None), None);
    }

    // --------------------------------------------------- event stream

    /// Encode one event-stream message (string headers only).
    fn frame(headers: &[(&str, &str)], payload: &str) -> Vec<u8> {
        let mut h = Vec::new();
        for (name, value) in headers {
            h.push(name.len() as u8);
            h.extend_from_slice(name.as_bytes());
            h.push(7);
            h.extend_from_slice(&(value.len() as u16).to_be_bytes());
            h.extend_from_slice(value.as_bytes());
        }
        let total = 12 + h.len() + payload.len() + 4;
        let mut out = Vec::new();
        out.extend_from_slice(&(total as u32).to_be_bytes());
        out.extend_from_slice(&(h.len() as u32).to_be_bytes());
        let prelude_crc = crc32(&out);
        out.extend_from_slice(&prelude_crc.to_be_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(payload.as_bytes());
        let crc = crc32(&out);
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }

    fn event(kind: &str, payload: &str) -> Vec<u8> {
        frame(
            &[
                (":message-type", "event"),
                (":event-type", kind),
                (":content-type", "application/json"),
            ],
            payload,
        )
    }

    #[test]
    fn crc32_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn decoder_handles_split_and_joined_frames() {
        let mut bytes = event("messageStart", r#"{"role":"assistant"}"#);
        bytes.extend(event(
            "contentBlockDelta",
            r#"{"contentBlockIndex":0,"delta":{"text":"Hi"}}"#,
        ));
        let mut d = EventStreamDecoder::default();
        // Byte by byte: nothing until a frame is whole, then both in order.
        let mut got = Vec::new();
        for b in &bytes {
            d.push(&[*b]);
            while let Some(m) = d.next_message().unwrap() {
                got.push(m);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].header(":event-type"), "messageStart");
        assert_eq!(
            got[1].payload,
            br#"{"contentBlockIndex":0,"delta":{"text":"Hi"}}"#
        );

        let mut corrupt = event("metadata", "{}");
        let last = corrupt.len() - 6;
        corrupt[last] ^= 0xFF;
        let mut d = EventStreamDecoder::default();
        d.push(&corrupt);
        assert!(d.next_message().is_err());
    }

    fn run(frames: Vec<Vec<u8>>) -> Result<Vec<ChatDelta>, ProviderError> {
        let mut d = EventStreamDecoder::default();
        let mut asm = EventAssembler::default();
        let mut out = Vec::new();
        for f in frames {
            d.push(&f);
            while let Some(m) = d.next_message().unwrap() {
                out.extend(asm.apply(&m)?);
            }
        }
        out.extend(asm.finish());
        Ok(out)
    }

    #[test]
    fn text_tool_use_usage_and_stop() {
        let out = run(vec![
            event("messageStart", r#"{"role":"assistant"}"#),
            event("contentBlockDelta", r#"{"contentBlockIndex":0,"delta":{"reasoningContent":{"text":"hmm"}}}"#),
            event("contentBlockDelta", r#"{"contentBlockIndex":1,"delta":{"text":"Let me look."}}"#),
            event("contentBlockStop", r#"{"contentBlockIndex":1}"#),
            event(
                "contentBlockStart",
                r#"{"contentBlockIndex":2,"start":{"toolUse":{"toolUseId":"t1","name":"read"}}}"#,
            ),
            event("contentBlockDelta", r#"{"contentBlockIndex":2,"delta":{"toolUse":{"input":"{\"path\":"}}}"#),
            event("contentBlockDelta", r#"{"contentBlockIndex":2,"delta":{"toolUse":{"input":"\"a.txt\"}"}}}"#),
            event("contentBlockStop", r#"{"contentBlockIndex":2}"#),
            event("messageStop", r#"{"stopReason":"tool_use"}"#),
            event("metadata", r#"{"usage":{"inputTokens":12,"outputTokens":7,"totalTokens":19},"metrics":{"latencyMs":5}}"#),
        ])
        .unwrap();
        assert!(matches!(&out[0], ChatDelta::Thinking(t) if t == "hmm"));
        assert!(matches!(&out[1], ChatDelta::Text(t) if t == "Let me look."));
        match &out[2] {
            ChatDelta::ToolCall(c) => {
                assert_eq!((c.id.as_str(), c.name.as_str()), ("t1", "read"));
                assert_eq!(c.arguments, json!({ "path": "a.txt" }));
            }
            other => panic!("expected a tool call, got {other:?}"),
        }
        assert!(matches!(
            &out[3],
            ChatDelta::Usage(Usage {
                prompt_tokens: 12,
                completion_tokens: 7
            })
        ));
        assert!(matches!(&out[4], ChatDelta::Done(StopReason::ToolUse)));
        assert_eq!(out.len(), 5);
    }

    #[test]
    fn exceptions_become_api_errors() {
        let err = run(vec![frame(
            &[
                (":message-type", "exception"),
                (":exception-type", "throttlingException"),
            ],
            r#"{"message":"Too many requests"}"#,
        )])
        .unwrap_err();
        match err {
            ProviderError::Api { status, message } => {
                assert_eq!(status, 429);
                assert_eq!(message, "throttlingException: Too many requests");
            }
            other => panic!("expected an api error, got {other:?}"),
        }
    }

    // ---------------------------------------------------- request body

    fn conversation(tools: bool) -> ChatRequest {
        let mut assistant = Message::assistant("Reading it.");
        assistant.tool_calls = vec![
            ToolCall {
                id: "t1".into(),
                name: "read".into(),
                arguments: json!({ "path": "a.txt" }),
            },
            ToolCall {
                id: "t2".into(),
                name: "browser".into(),
                arguments: json!({ "action": "screenshot" }),
            },
        ];
        let mut shot = Message::tool_result("t2", "Screenshot.");
        shot.images = vec![crate::Image {
            media_type: "image/jpeg".into(),
            data: "QUJD".into(),
        }];
        ChatRequest {
            model: "us.anthropic.claude-x-v1:0".into(),
            messages: vec![
                Message::system("Be brief."),
                Message::user("What's in a.txt?"),
                assistant,
                Message::tool_result("t1", ""),
                shot,
            ],
            tools: if tools {
                vec![ToolSchema {
                    name: "read".into(),
                    description: "Read a file".into(),
                    parameters: json!({ "type": "object" }),
                }]
            } else {
                vec![]
            },
            params: GenParams {
                temperature: Some(0.2),
                ..GenParams::default()
            },
            format: None,
        }
    }

    #[test]
    fn body_uses_converse_blocks() {
        let body = build_body(&conversation(true));
        assert_eq!(body["system"], json!([{ "text": "Be brief." }]));
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(
            messages.len(),
            3,
            "the two tool results share one user turn"
        );
        assert_eq!(
            messages[0],
            json!({ "role": "user", "content": [{ "text": "What's in a.txt?" }] })
        );
        let assistant = &messages[1]["content"];
        assert_eq!(assistant[0], json!({ "text": "Reading it." }));
        assert_eq!(
            assistant[1],
            json!({ "toolUse": { "toolUseId": "t1", "name": "read", "input": { "path": "a.txt" } } })
        );
        let results = &messages[2]["content"];
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(results[0]["toolResult"]["toolUseId"], "t1");
        assert_eq!(results[0]["toolResult"]["content"][0]["text"], "(empty)");
        assert_eq!(
            results[1]["toolResult"]["content"][1],
            json!({ "image": { "format": "jpeg", "source": { "bytes": "QUJD" } } })
        );
        assert_eq!(
            body["inferenceConfig"]["maxTokens"], 8192,
            "Claude gets room to answer"
        );
        assert!((body["inferenceConfig"]["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        assert_eq!(body["toolConfig"]["tools"][0]["toolSpec"]["name"], "read");
        assert_eq!(
            body["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"],
            json!({ "type": "object" })
        );
    }

    #[test]
    fn without_tools_the_history_is_plain_text() {
        let body = build_body(&conversation(false));
        assert!(body.get("toolConfig").is_none());
        let text = body["messages"].to_string();
        assert!(
            !text.contains("toolUse") && !text.contains("toolResult"),
            "{text}"
        );
        assert!(text.contains("[called the read tool with"), "{text}");
        assert!(text.contains("[tool result]"), "{text}");
    }

    #[test]
    fn which_models_see_images() {
        assert!(model_sees_images("us.anthropic.claude-x-v1:0"));
        assert!(model_sees_images("amazon.nova-pro-v1:0"));
        assert!(!model_sees_images("amazon.nova-micro-v1:0"));
        assert!(!model_sees_images("deepseek.r1-v1:0"));
        assert!(!model_sees_images("mistral.mistral-large-2407-v1:0"));
    }
}
