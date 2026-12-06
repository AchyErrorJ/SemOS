//! M22 — Claude agent core.
//!
//! The reasoning loop for a native Claude Code-style agent: frame an Anthropic
//! Messages-API request (model + system + multi-turn messages + tool defs),
//! parse the response (assistant text and/or a `tool_use` block), run the
//! requested tool against the kernel (FS, shell), and feed the result back as
//! a `tool_result` for the next turn.
//!
//! This module is the *protocol + tools* — independent of the network. The
//! live HTTPS round-trip (Stage B) reuses the Phase-8 TLS transport; the
//! conversation loop + TUI (Stage C) drive this. It lives in the binary crate
//! because it leans on the global allocator for JSON string work and on the
//! kernel-side syscall surface for tools.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use kernel_core::syscall::{dispatch, numbers::*, StatX};

#[cfg(feature = "agent-checkpoints")]
fn checkpoint() {
    crate::logfile::run();
}

#[cfg(not(feature = "agent-checkpoints"))]
fn checkpoint() {}

/// A conversation turn. `content` is already-formatted JSON for the content
/// array of one message (text block, or a tool_result block).
pub struct Message {
    pub role: &'static str, // "user" | "assistant"
    pub content_json: String,
}

impl Message {
    /// A plain user/assistant text message.
    pub fn text(role: &'static str, text: &str) -> Self {
        Self {
            role,
            content_json: format!("[{{\"type\":\"text\",\"text\":\"{}\"}}]", json_escape(text)),
        }
    }

    /// A user message carrying a tool_result for `tool_use_id`.
    pub fn tool_result(tool_use_id: &str, result: &str) -> Self {
        Self {
            role: "user",
            content_json: format!(
                "[{{\"type\":\"tool_result\",\"tool_use_id\":\"{}\",\"content\":\"{}\"}}]",
                json_escape(tool_use_id),
                json_escape(result)
            ),
        }
    }

    /// The assistant turn that issued a tool_use — must be replayed in the
    /// message history before the matching tool_result (Anthropic requirement).
    /// `input_json` is the raw input object, inserted verbatim.
    pub fn assistant_tool_use(tu: &ToolUse) -> Self {
        let content_json = if tu.assistant_content_json.is_empty() {
            format!(
                "[{{\"type\":\"tool_use\",\"id\":\"{}\",\"name\":\"{}\",\"input\":{}}}]",
                json_escape(&tu.id),
                json_escape(&tu.name),
                tu.input_json
            )
        } else {
            tu.assistant_content_json.clone()
        };
        Self {
            role: "assistant",
            content_json,
        }
    }
}

/// First non-empty of the two compile-time env values, else `default`.
///
/// Critically treats a **set-but-empty** env var as absent. The dev shell
/// exports `ANTHROPIC_BASE_URL=` / `ANTHROPIC_MODEL=` (empty) for Claude Code,
/// and a plain `.or().unwrap_or()` chain would take that `Some("")` and
/// shadow the default — which silently produced an empty host/model in the
/// first bake (caught by the boot endpoint-probe on 2026-07-22).
fn first_nonempty(
    primary: Option<&'static str>,
    secondary: Option<&'static str>,
    default: &'static str,
) -> &'static str {
    if let Some(s) = primary {
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(s) = secondary {
        if !s.is_empty() {
            return s;
        }
    }
    default
}

/// The API key for outbound requests. Compile-time only (so it lands in the
/// gitignored binary, never in source/git); empty if not set. Reads the
/// exo-agent-style `KIMI_API_KEY` first, falling back to the older
/// `ANTHROPIC_KEY` so pre-existing build scripts keep working. The persistent
/// (runtime) mechanism is a future `/etc/agent.conf` read.
pub fn api_key() -> &'static str {
    first_nonempty(option_env!("KIMI_API_KEY"), option_env!("ANTHROPIC_KEY"), "")
}

/// Base URL of the (Anthropic-Messages-compatible) endpoint. Compile-time only
/// (mirrors `api_key()` — lands only in the gitignored binary), so a build can
/// target any provider that speaks the Anthropic Messages wire format. Reads
/// `KIMI_BASE_URL` first, then `ANTHROPIC_BASE_URL`; defaults to the Kimi
/// Coding endpoint (matches Orchestre's `kimi_worker.py`).
///
/// The TLS layer needs no changes to support an alternate provider as long as
/// it's fronted by the same pinned intermediate (`tls::spki_pin`, GTS WE1) —
/// confirmed for api.kimi.com 2026-07-22 (identical WE1 SPKI hash to
/// api.anthropic.com). A provider behind a different CA would need a second
/// pin added there.
fn base_url() -> &'static str {
    first_nonempty(
        option_env!("KIMI_BASE_URL"),
        option_env!("ANTHROPIC_BASE_URL"),
        "https://api.kimi.com/coding",
    )
}

/// Host portion of [`base_url`] — used as both the DNS/TCP target and the TLS
/// SNI.
pub fn endpoint_host() -> &'static str {
    let u = base_url();
    let u = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
        .unwrap_or(u);
    match u.find('/') {
        Some(i) => &u[..i],
        None => u,
    }
}

/// Path prefix from [`base_url`] (empty for the plain Anthropic API), with
/// any trailing slash trimmed so it can be concatenated with `/v1/messages`.
fn endpoint_path_prefix() -> &'static str {
    let u = base_url();
    let u = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
        .unwrap_or(u);
    match u.find('/') {
        Some(i) => u[i..].trim_end_matches('/'),
        None => "",
    }
}

/// Full Messages-API path for outbound requests, e.g. `/v1/messages` or
/// `/coding/v1/messages`.
pub fn endpoint_path() -> String {
    format!("{}/v1/messages", endpoint_path_prefix())
}

/// Model identifier for outbound requests. Compile-time only (mirrors
/// `api_key()`). Reads `KIMI_MODEL` first, then `ANTHROPIC_MODEL`; defaults to
/// K3.1 Pro Highspeed on the Kimi Coding endpoint.
pub fn model_name() -> &'static str {
    first_nonempty(
        option_env!("KIMI_MODEL"),
        option_env!("ANTHROPIC_MODEL"),
        "k3.1-pro-highspeed",
    )
}

/// Resolve the configured endpoint host to an IP, caching the first successful
/// lookup. If DNS fails, only the real Anthropic API has a hardcoded fallback.
static ENDPOINT_IP: spin::Mutex<Option<kernel_core::net::Ipv4Address>> =
    spin::Mutex::new(None);

fn resolve_endpoint() -> Option<kernel_core::net::Ipv4Address> {
    use kernel_core::net::Ipv4Address;
    if let Some(ip) = *ENDPOINT_IP.lock() {
        return Some(ip);
    }
    let host = endpoint_host();
    let ip = match kernel_core::net::resolve(host) {
        Some(ip) => Some(ip),
        None if host == "api.anthropic.com" => Some(Ipv4Address::new(160, 79, 104, 10)),
        None => None,
    };
    *ENDPOINT_IP.lock() = ip;
    ip
}

/// What the model asked for in a response: free text and/or one tool call.
#[derive(Default)]
pub struct AgentResponse {
    pub text: Option<String>,
    pub tool_use: Option<ToolUse>,
}

pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub input_json: String, // the raw `input` object, e.g. {"path":"/x"}
    pub assistant_content_json: String,
}

/// Escape a string for embedding in a JSON string literal (the subset we
/// produce: quotes, backslashes, control chars → \uXXXX or \n etc.).
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The agent's tool definitions, as the JSON array the Messages API expects.
/// Kept small and string-literal for now (no per-tool schema builder).
pub fn tools_json() -> &'static str {
    concat!(
        "[",
        "{\"name\":\"read_file\",\"description\":\"Read a file's contents.\",",
        "\"input_schema\":{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"}},\"required\":[\"path\"]}},",
        "{\"name\":\"write_file\",\"description\":\"Write contents to a file (creates/overwrites by default). Keep each call under ~2000 chars of content; for bigger files pass \\\"append\\\":true to append a chunk to the existing end instead of truncating.\",",
        "\"input_schema\":{\"type\":\"object\",\"properties\":{\"path\":{\"type\":\"string\"},\"content\":{\"type\":\"string\"},\"append\":{\"type\":\"boolean\"}},\"required\":[\"path\",\"content\"]}},",
        "{\"name\":\"bash\",\"description\":\"Run one command in a fresh sem-sh shell and return its output plus exit status. cd and environment changes do NOT persist between calls; use absolute paths or chain commands with &&. Supports ; sequencing, | pipes, < > >> redirection, $VAR, and builtins: echo, pwd, cd, ls, cat, grep PATTERN [file], which, env, true, false, ps (tasks+tiers), free (heap), uptime, netinfo (network/NIC diagnostics), fetch URL (HTTP GET), ask QUESTION. External programs run from /bin (PATH also includes /apps), so an ELF the agent compiles into /apps runs by name.\",",
        "\"input_schema\":{\"type\":\"object\",\"properties\":{\"command\":{\"type\":\"string\"}},\"required\":[\"command\"]}},",
        "{\"name\":\"compile\",\"description\":\"Compile a no_std/no_main Rust source file to a runnable ELF with the on-device semos-rustc compiler. Always provide source and out. To run the program by a bare shell name, use out=/apps/<name> with no .elf suffix, then run <name>. If out has a suffix, run that exact path instead. The result includes compiler output, exit status, and any timeout.\",",
        "\"input_schema\":{\"type\":\"object\",\"properties\":{\"source\":{\"type\":\"string\"},\"out\":{\"type\":\"string\"}},\"required\":[\"source\"]}}",
        "]"
    )
}

/// Build the JSON body for POST /v1/messages with the full conversation +
/// tool definitions. `system` may be empty.
pub fn build_request(model: &str, max_tokens: u32, system: &str, messages: &[Message]) -> String {
    let mut body = String::with_capacity(1024);
    body.push_str("{\"model\":\"");
    body.push_str(&json_escape(model));
    body.push_str("\",\"max_tokens\":");
    body.push_str(&format!("{}", max_tokens));
    // K3.1 requires thinking; use low effort to bound latency and response size.
    // Older models keep thinking disabled to avoid large reasoning blocks.
    if model.starts_with("k3.1-pro") {
        body.push_str(",\"reasoning_effort\":\"low\"");
    } else {
        body.push_str(",\"thinking\":{\"type\":\"disabled\"}");
    }
    if !system.is_empty() {
        body.push_str(",\"system\":\"");
        body.push_str(&json_escape(system));
        body.push('"');
    }
    body.push_str(",\"tools\":");
    body.push_str(tools_json());
    body.push_str(",\"messages\":[");
    for (i, m) in messages.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        body.push_str("{\"role\":\"");
        body.push_str(m.role);
        body.push_str("\",\"content\":");
        body.push_str(&m.content_json);
        body.push('}');
    }
    body.push_str("]}");
    body
}

/// Build a plain (tool-free) Messages request — for the shell `ask` builtin,
/// which wants a direct text answer, not a tool-use turn.
pub fn build_query(model: &str, max_tokens: u32, system: &str, messages: &[Message]) -> String {
    let mut body = String::with_capacity(512);
    body.push_str("{\"model\":\"");
    body.push_str(&json_escape(model));
    body.push_str("\",\"max_tokens\":");
    body.push_str(&format!("{}", max_tokens));
    // Match build_request's model-specific thinking configuration.
    if model.starts_with("k3.1-pro") {
        body.push_str(",\"reasoning_effort\":\"low\"");
    } else {
        body.push_str(",\"thinking\":{\"type\":\"disabled\"}");
    }
    if !system.is_empty() {
        body.push_str(",\"system\":\"");
        body.push_str(&json_escape(system));
        body.push('"');
    }
    body.push_str(",\"messages\":[");
    for (i, m) in messages.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        body.push_str("{\"role\":\"");
        body.push_str(m.role);
        body.push_str("\",\"content\":");
        body.push_str(&m.content_json);
        body.push('}');
    }
    body.push_str("]}");
    body
}

// ============================================================================
// Response parsing — a minimal scanner for the Anthropic response shape.
// ============================================================================
//
// We don't carry a full JSON parser; the response is machine-generated and
// regular, so we scan for the specific blocks we care about inside
// `"content":[ ... ]`: a `"type":"text"` block (→ assistant text) and a
// `"type":"tool_use"` block (→ id/name/input).

/// Find the value of a JSON string field `"key":"value"` starting from `from`.
/// Returns (value, index just past the closing quote). Handles `\"` escapes.
fn scan_string_field(s: &[u8], key: &str, from: usize) -> Option<(String, usize)> {
    fn hex4(s: &[u8]) -> Option<u32> {
        if s.len() < 4 {
            return None;
        }
        let mut value = 0u32;
        for &b in &s[..4] {
            let digit = match b {
                b'0'..=b'9' => (b - b'0') as u32,
                b'a'..=b'f' => (b - b'a' + 10) as u32,
                b'A'..=b'F' => (b - b'A' + 10) as u32,
                _ => return None,
            };
            value = (value << 4) | digit;
        }
        Some(value)
    }

    let pat = format!("\"{}\"", key);
    let pat = pat.as_bytes();
    let mut i = from;
    while i + pat.len() < s.len() {
        if &s[i..i + pat.len()] == pat {
            // Skip to the colon, optional spaces, then the opening quote.
            let mut j = i + pat.len();
            while j < s.len() && (s[j] == b' ' || s[j] == b':') {
                j += 1;
            }
            if j >= s.len() || s[j] != b'"' {
                i += pat.len();
                continue;
            }
            j += 1; // past opening quote
            let mut out = String::new();
            while j < s.len() {
                match s[j] {
                    b'\\' if j + 1 < s.len() => {
                        let e = s[j + 1];
                        if e == b'u' {
                            let first = hex4(s.get(j + 2..j + 6)?)?;
                            j += 6;
                            let codepoint = if (0xD800..=0xDBFF).contains(&first) {
                                if s.get(j..j + 2) != Some(b"\\u") {
                                    return None;
                                }
                                let second = hex4(s.get(j + 2..j + 6)?)?;
                                if !(0xDC00..=0xDFFF).contains(&second) {
                                    return None;
                                }
                                j += 6;
                                0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                            } else if (0xDC00..=0xDFFF).contains(&first) {
                                return None;
                            } else {
                                first
                            };
                            out.push(char::from_u32(codepoint)?);
                            continue;
                        }
                        match e {
                            b'n' => out.push('\n'),
                            b'r' => out.push('\r'),
                            b't' => out.push('\t'),
                            b'b' => out.push('\u{0008}'),
                            b'f' => out.push('\u{000c}'),
                            b'"' => out.push('"'),
                            b'\\' => out.push('\\'),
                            b'/' => out.push('/'),
                            _ => return None,
                        }
                        j += 2;
                    }
                    b'"' => return Some((out, j + 1)),
                    c if c < 0x80 => {
                        out.push(c as char);
                        j += 1;
                    }
                    _ => {
                        let width = match s[j] {
                            0xC2..=0xDF => 2,
                            0xE0..=0xEF => 3,
                            0xF0..=0xF4 => 4,
                            _ => return None,
                        };
                        let text = core::str::from_utf8(s.get(j..j + width)?).ok()?;
                        out.push_str(text);
                        j += width;
                    }
                }
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Find `"key":{ ... }` and return the raw object text (including braces).
fn scan_object_field(s: &[u8], key: &str, from: usize) -> Option<(String, usize)> {
    let pat = format!("\"{}\"", key);
    let pat = pat.as_bytes();
    let mut i = from;
    while i + pat.len() < s.len() {
        if &s[i..i + pat.len()] == pat {
            let mut j = i + pat.len();
            while j < s.len() && (s[j] == b' ' || s[j] == b':') {
                j += 1;
            }
            if j >= s.len() || s[j] != b'{' {
                i += pat.len();
                continue;
            }
            let start = j;
            let mut depth = 0i32;
            let mut in_str = false;
            let mut esc = false;
            while j < s.len() {
                let c = s[j];
                if in_str {
                    if esc {
                        esc = false;
                    } else if c == b'\\' {
                        esc = true;
                    } else if c == b'"' {
                        in_str = false;
                    }
                } else {
                    match c {
                        b'"' => in_str = true,
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                let obj = core::str::from_utf8(&s[start..=j]).ok()?.into();
                                return Some((obj, j + 1));
                            }
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Find `"key":[ ... ]` and return the raw array text (including brackets).
fn scan_array_field(s: &[u8], key: &str, from: usize) -> Option<(String, usize)> {
    let pat = format!("\"{}\"", key);
    let pat = pat.as_bytes();
    let mut i = from;
    while i + pat.len() < s.len() {
        if &s[i..i + pat.len()] == pat {
            let mut j = i + pat.len();
            while j < s.len() && (s[j] == b' ' || s[j] == b':') {
                j += 1;
            }
            if j >= s.len() || s[j] != b'[' {
                i += pat.len();
                continue;
            }
            let start = j;
            let mut depth = 0i32;
            let mut in_str = false;
            let mut esc = false;
            while j < s.len() {
                let c = s[j];
                if in_str {
                    if esc {
                        esc = false;
                    } else if c == b'\\' {
                        esc = true;
                    } else if c == b'"' {
                        in_str = false;
                    }
                } else {
                    match c {
                        b'"' => in_str = true,
                        b'[' => depth += 1,
                        b']' => {
                            depth -= 1;
                            if depth == 0 {
                                let array = core::str::from_utf8(&s[start..=j]).ok()?.into();
                                return Some((array, j + 1));
                            }
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
            return None;
        }
        i += 1;
    }
    None
}

/// Parse an Anthropic Messages-API response body. Extracts the first text
/// block and the first tool_use block (either may be absent).
pub fn parse_response(body: &str) -> AgentResponse {
    let s = body.as_bytes();
    let mut resp = AgentResponse::default();
    let content_json = scan_array_field(s, "content", 0)
        .map(|(v, _)| v)
        .unwrap_or_default();

    // tool_use: locate the block, then read its name/id/input after that point.
    if let Some(tu_at) = find(s, b"\"type\":\"tool_use\"") {
        let id = scan_string_field(s, "id", tu_at).map(|(v, _)| v);
        let name = scan_string_field(s, "name", tu_at).map(|(v, _)| v);
        let input = scan_object_field(s, "input", tu_at).map(|(v, _)| v);
        if let (Some(id), Some(name)) = (id, name) {
            let assistant_content_json = if content_json.matches("\"type\":\"tool_use\"").count() == 1 {
                content_json.clone()
            } else {
                String::new()
            };
            resp.tool_use = Some(ToolUse {
                id,
                name,
                input_json: input.unwrap_or_else(|| String::from("{}")),
                assistant_content_json,
            });
        }
    }

    // text block.
    if let Some(t_at) = find(s, b"\"type\":\"text\"") {
        if let Some((txt, _)) = scan_string_field(s, "text", t_at) {
            resp.text = Some(txt);
        }
    }
    resp
}

/// First index of `needle` in `hay`, or None.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

// ============================================================================
// Live transport — POST the request to api.anthropic.com over the TLS stack.
// ============================================================================

/// Wrap a JSON body in a full HTTP/1.1 POST to /v1/messages. `api_key` is
/// added as `x-api-key` when non-empty (empty → expect a 401, which still
/// proves the round-trip). When `keep_alive`, request `Connection: keep-alive`
/// so the TLS connection survives the response and the next turn reuses it
/// (see `Session`); otherwise `Connection: close` (one-shot, read-until-EOF).
pub fn build_http_request(body: &str, api_key: &str, keep_alive: bool) -> String {
    let mut req = String::with_capacity(body.len() + 256);
    req.push_str("POST ");
    req.push_str(&endpoint_path());
    req.push_str(" HTTP/1.1\r\n");
    req.push_str("Host: ");
    req.push_str(endpoint_host());
    req.push_str("\r\n");
    req.push_str("User-Agent: semantic-os/0.1\r\n");
    req.push_str("Content-Type: application/json\r\n");
    req.push_str("anthropic-version: 2023-06-01\r\n");
    if !api_key.is_empty() {
        req.push_str("x-api-key: ");
        req.push_str(api_key);
        req.push_str("\r\n");
    }
    req.push_str(if keep_alive {
        "Connection: keep-alive\r\n"
    } else {
        "Connection: close\r\n"
    });
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    req.push_str(body);
    req
}

/// Is `resp` a complete HTTP response? On a keep-alive connection the server
/// does NOT close after the body, so we can't read-until-EOF — we must frame
/// each response exactly. Returns `true` once the body is fully present:
///   - chunked: scan chunk frames until the terminating zero-chunk — exact,
///     not a substring search for `0\r\n\r\n`, and no large scratch buffer.
///   - Content-Length: the body has reached the declared length.
/// Returns `false` (need more bytes) until then. A response with neither
/// framing header can only be delimited by close, so it never reports complete
/// here — the read loop falls back to EOF for that case.
fn response_complete(resp: &[u8]) -> bool {
    let sep = b"\r\n\r\n";
    let hdr_end = match find(resp, sep) {
        Some(i) => i,
        None => return false, // headers not fully received yet
    };
    let headers = &resp[..hdr_end];
    let body = &resp[hdr_end + sep.len()..];
    if kernel_core::net::http::is_chunked(headers) {
        kernel_core::net::http::chunked_complete(body)
    } else if let Some(clen) = kernel_core::net::http::content_length(headers) {
        body.len() >= clen
    } else {
        false
    }
}

/// Send `request` to api.anthropic.com:443 over the Phase-8 TLS transport and
/// read the response into `resp_out`. Resolves the host (DNS, hardcoded
/// fallback), connects (TLS 1.3 handshake + cert pin), sends, reads until the
/// server closes (we send `Connection: close`), and closes. Returns bytes read.
///
/// Wrapped in a small retry loop: the single-static-socket model occasionally
/// races the prior connection's teardown (SLIRP/smoltcp) on back-to-back
/// connects, so a fresh connection's first read can come back empty. Rather
/// than fail the whole agent turn on a transient, we tear down and reconnect.
/// Our requests are read-only/idempotent for this purpose, so a resend is safe.
pub fn send_over_tls(request: &[u8], resp_out: &mut [u8]) -> Result<usize, &'static str> {
    // 3 attempts: absorbs the common single-socket reconnect flake (empty first
    // read) without grinding — a *failing* attempt can sit on the 30 s recv idle
    // timeout, so a high cap turns a bad-luck streak into a multi-minute stall.
    // The residual flake (rare total failure) is the documented single-socket
    // limitation; a proper connection pool can address it later.
    const MAX_ATTEMPTS: u32 = 3;
    let mut last_err = "no attempt";
    for attempt in 1..=MAX_ATTEMPTS {
        match send_over_tls_once(request, resp_out, attempt) {
            Ok(n) if n > 0 => return Ok(n),
            Ok(_) => {
                last_err = "empty response";
                crate::println!("    [tls] attempt {} got 0 bytes — retrying", attempt);
            }
            Err(e) => {
                last_err = e;
                crate::println!("    [tls] attempt {} failed ({}) — retrying", attempt, e);
            }
        }
        // Let the failed connection's teardown drain before reconnecting.
        for _ in 0..200 {
            kernel_core::net::poll();
        }
    }
    Err(last_err)
}

/// One connect → send → recv → close cycle. See `send_over_tls`.
fn send_over_tls_once(
    request: &[u8],
    resp_out: &mut [u8],
    attempt: u32,
) -> Result<usize, &'static str> {
    use kernel_core::llm::transport::NetworkTransport;
    use kernel_core::tls::transport_tls::{configure_global, global_tls_transport};

    let sni = endpoint_host();
    const PORT: u16 = 443;

    let ip = match resolve_endpoint() {
        Some(ip) => ip,
        None => return Err("dns resolve failed (no fallback for custom host)"),
    };
    crate::println!("    [tls] attempt {}: resolved, connecting...", attempt);
    configure_global(ip, PORT);

    unsafe {
        let mut t = global_tls_transport();
        if t.connect(sni, PORT).is_err() {
            t.close();
            return Err("tls connect failed");
        }
        crate::println!("    [tls] connected, sending {} B...", request.len());
        // Send the whole request.
        let mut sent = 0;
        while sent < request.len() {
            match t.send(&request[sent..]) {
                Ok(0) => break,
                Ok(n) => sent += n,
                Err(_) => {
                    crate::println!(
                        "    [tls] send error after {} B: {:?}",
                        sent,
                        kernel_core::tls::transport_tls::TlsTransport::last_io_error()
                    );
                    t.close();
                    return Err("send failed");
                }
            }
        }
        crate::println!("    [tls] sent {} B, receiving...", sent);
        // Read until EOF (server closes after the response) or buffer full.
        let mut got = 0;
        for _ in 0..64 {
            if got == resp_out.len() {
                break;
            }
            match t.recv(&mut resp_out[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => break,
            }
        }
        crate::println!("    [tls] recv done: {} B", got);
        t.close();
        Ok(got)
    }
}

/// A keep-alive HTTP/1.1 session over ONE persistent TLS connection to
/// api.anthropic.com. A multi-turn agent conversation opens a single session
/// and issues several `request`s over it — one TLS handshake for the whole
/// conversation instead of a fresh connect per turn. That's the fix for the
/// single-socket reconnect flake: the flake is in *reconnecting*, so we stop
/// reconnecting between turns. Responses are framed exactly (chunked terminator
/// / Content-Length via `response_complete`) so the connection stays open and
/// we never wait out a trailing idle timeout. If the peer drops the connection
/// mid-conversation, `request` transparently reconnects once and resends.
pub struct Session {
    connected: bool,
}

impl Session {
    const PORT: u16 = 443;

    /// Open the session: resolve + TLS handshake, retried a few times to absorb
    /// the rotating-port reconnect flake on the very first connect.
    pub fn open() -> Result<Self, &'static str> {
        let mut s = Session { connected: false };
        for attempt in 1..=3 {
            if crate::keyboard::abort_requested()
                || crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed)
            {
                return Err("aborted by user (Ctrl+C/Esc)");
            }
            crate::println!("    [tls] session connect attempt {}...", attempt);
            checkpoint();
            if s.connect() {
                crate::println!("    [tls] session established (keep-alive)");
                checkpoint();
                return Ok(s);
            }
            for _ in 0..200 {
                kernel_core::net::poll();
            }
        }
        Err("session connect failed")
    }

    fn connect(&mut self) -> bool {
        use kernel_core::llm::transport::NetworkTransport;
        use kernel_core::tls::transport_tls::{configure_global, global_tls_transport};
        let sni = endpoint_host();
        let ip = match resolve_endpoint() {
            Some(ip) => ip,
            None => {
                self.connected = false;
                return false;
            }
        };
        crate::println!("    [tls] endpoint resolved, starting handshake");
        checkpoint();
        configure_global(ip, Self::PORT);
        unsafe {
            let mut t = global_tls_transport();
            if t.connect(sni, Self::PORT).is_err() {
                t.close();
                self.connected = false;
                return false;
            }
        }
        self.connected = true;
        true
    }

    fn force_close(&mut self) {
        use kernel_core::llm::transport::NetworkTransport;
        use kernel_core::tls::transport_tls::global_tls_transport;
        crate::println!("    [tls] closing session");
        checkpoint();
        unsafe {
            global_tls_transport().close();
        }
        self.connected = false;
        for _ in 0..200 {
            kernel_core::net::poll();
        }
        // Give the local socket teardown time to settle before allocating a
        // replacement connection. Poll counts are not a delay.
        let _ = dispatch(SYS_SLEEP, 31, 0, 0, 0);
        crate::println!("    [tls] session closed");
        checkpoint();
    }

    /// Send one request and read one complete response over the live
    /// connection. On a transport error or a dropped connection, reconnect once
    /// and resend (our requests are idempotent for this purpose).
    pub fn request(&mut self, request: &[u8], resp_out: &mut [u8]) -> Result<usize, &'static str> {
        let mut last_err = "no attempt";
        // Up to 4 tries: the *initial* connect of a session is still a
        // reconnect-within-the-boot and can hit the single-socket flake (a fast
        // recv error, not a slow timeout), so retrying is cheap. Once a turn
        // succeeds, subsequent turns reuse the live connection with no reconnect.
        for attempt in 1..=4 {
            if crate::keyboard::abort_requested()
                || crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed)
            {
                self.force_close();
                return Err("aborted by user (Ctrl+C/Esc)");
            }
            if !self.connected && !self.connect() {
                last_err = "reconnect failed";
                for _ in 0..200 {
                    kernel_core::net::poll();
                }
                continue;
            }
            match self.send_and_read(request, resp_out) {
                Ok(n) if n > 0 => return Ok(n),
                Ok(_) => last_err = "empty response",
                Err(e) => last_err = e,
            }
            crate::println!("    [tls] request attempt {} failed ({}) — reconnecting", attempt, last_err);
            self.force_close();
        }
        Err(last_err)
    }

    fn send_and_read(&mut self, request: &[u8], resp_out: &mut [u8]) -> Result<usize, &'static str> {
        use kernel_core::llm::transport::NetworkTransport;
        use kernel_core::tls::transport_tls::global_tls_transport;
        unsafe {
            let mut t = global_tls_transport();
            crate::println!("    [tls] sending {} B (keep-alive)", request.len());
            checkpoint();
            // Send the whole request on the live connection.
            let mut sent = 0;
            while sent < request.len() {
                match t.send(&request[sent..]) {
                    Ok(0) => return Err("send returned 0"),
                    Ok(n) => sent += n,
                    Err(_) => {
                        self.connected = false;
                        return Err("send failed");
                    }
                }
            }
            crate::println!("    [tls] sent {} B (keep-alive), receiving framed...", sent);
            checkpoint();
            // Read exactly one framed response; the connection stays OPEN. We
            // return the instant the body is complete — no trailing recv that
            // would block on the idle timeout (the read-until-EOF path's cost).
            let mut got = 0;
            for _ in 0..256 {
                if response_complete(&resp_out[..got]) {
                    crate::println!("    [tls] framed response: {} B (conn kept alive)", got);
                    checkpoint();
                    return Ok(got);
                }
                if got == resp_out.len() {
                    return Ok(got); // buffer full — best effort
                }
                match t.recv(&mut resp_out[got..]) {
                    Ok(0) => {
                        // Peer closed. Complete only if framing says so.
                        self.connected = false;
                        return if response_complete(&resp_out[..got]) {
                            Ok(got)
                        } else {
                            Err("eof before complete")
                        };
                    }
                    Ok(n) => got += n,
                    Err(_) => {
                        crate::println!(
                            "    [tls] post-handshake error: {:?}",
                            kernel_core::tls::transport_tls::TlsTransport::last_io_error()
                        );
                        self.connected = false;
                        return Err("recv failed");
                    }
                }
            }
            Err("response did not complete")
        }
    }

    /// Tear the session down immediately. Idempotent.
    pub fn close(&mut self) {
        if self.connected {
            self.force_close();
        }
    }
}

/// Copy `s` into `out` (truncating to fit) and return the byte count.
fn write_out(out: &mut [u8], s: &str) -> usize {
    let b = s.as_bytes();
    let n = b.len().min(out.len());
    out[..n].copy_from_slice(&b[..n]);
    n
}

/// The shell `ask` builtin's engine: send `prompt` to Claude as a single
/// tool-free turn over one keep-alive TLS connection, and write the plain-text
/// answer into `out` (returning its length). This is the OS's LLM, reachable
/// from the shell — `ask "question"` or `cmd | ask "..."`. Degrades to a clear
/// message (not a hang) when there's no key or the network is unavailable.
///
/// NOTE (security): the prompt is sent verbatim to the external API. Whatever
/// the caller pipes in is disclosed — tier-aware redaction (so the LLM can't be
/// fed Secret-tier content) is the planned guard, not yet enforced here.
pub fn ask(prompt: &str, out: &mut [u8]) -> usize {
    let key = api_key();
    if key.is_empty() {
        return write_out(out, "ask: no ANTHROPIC_KEY configured in this build");
    }
    if prompt.is_empty() {
        return write_out(out, "ask: empty prompt");
    }

    let model = model_name();
    let sys = "You are a terse assistant embedded in the Semantic OS shell. Answer in one or two plain sentences, no preamble.";
    let msgs = [Message::text("user", prompt)];
    let req = build_query(model, 2048, sys, &msgs);
    let http = build_http_request(&req, key, true);

    let mut session = match Session::open() {
        Ok(s) => s,
        Err(e) => return write_out(out, &format!("ask: connection failed ({})", e)),
    };
    // Heap buffers, not stack buffers: `ask()` is nested under the fullscreen
    // TUI path, so keeping the HTTP response and body scratch arrays on
    // the stack reintroduced the layout-sensitive overflow class called out in
    // the 2026-07-17 review. The request/parse strings are already heap-backed;
    // put the fixed-size transport buffers there too.
    let mut resp = Box::new([0u8; RESP_CAP]);
    let n = match session.request(http.as_bytes(), &mut resp[..]) {
        Ok(n) => n,
        Err(e) => {
            session.close();
            return write_out(out, &format!("ask: request failed ({})", e));
        }
    };
    session.close();

    let mut body = Box::new([0u8; RESP_CAP]);
    let bn = decode_body(&resp[..n], &mut body[..]);
    let parsed = parse_response(&String::from_utf8_lossy(&body[..bn]));
    match parsed.text {
        Some(t) if !t.trim().is_empty() => write_out(out, t.trim()),
        _ => {
            let status = http_status(&resp[..n]).unwrap_or(0);
            write_out(out, &format!("ask: no answer (HTTP {})", status))
        }
    }
}

/// HTTP response + decoded-body buffer size for `ask` and `run_agent`.
/// 8 KiB was the tetris killer: a whole-game write_file call is a >8 KiB
/// response, the buffer truncated the JSON mid-tool_use, and the loop bailed
/// with "no answer". 64 KiB plus the system prompt's chunking rule (append
/// mode for big files) keeps large generations alive. Heap-allocated at both
/// call sites.
const RESP_CAP: usize = 65536;

/// The system prompt for the agentic loop. Tells the model it drives a real
/// bare-metal shell through tools, and to finish with a short plain-text answer
/// once the work is done (a text turn with no tool_use ends the loop).
///
/// The semos-rustc paragraph is load-bearing: the on-device compiler is a
/// minimal Cranelift pipeline, and code outside that shape compiles to
/// panics/ICEs (the "agent writes tetris from scratch" failure). The chunking
/// paragraph exists because the whole file content rides in ONE tool-call
/// response — a >RESP_CAP response truncates and kills the turn.
const AGENT_SYSTEM: &str = "You are the resident agent of Semantic OS, a bare-metal \
Rust operating system. SemOS is NOT Linux: do not assume /home, /root, /usr, /etc, \
or a host project checkout exists. Start with `bash ls /`, and use only paths you \
have confirmed with ls or a successful file operation. Never invent directories. \
Every bash call is a fresh shell: cd and environment changes do not persist, so \
use absolute paths or chain related commands with && in one call. The shell has \
no head, wc, ls -la, grep flags, or /dev/null. Use only ls [dir], cat [file], and \
grep PATTERN [file]. You act by calling read_file, write_file, bash, and compile. \
Work in small concrete steps, \
and treat tool errors as facts: change the command or path instead of repeating \
the same failed call. To add a program, write no_std/no_main Rust source such as \
/apps/foo.rs, compile with source=/apps/foo.rs and out=/apps/foo, then verify with \
`bash foo`. If out ends in .elf, run that exact path instead; foo and foo.elf are \
different files. Export `#[no_mangle] pub extern \"C\" fn _start() -> !`; it must \
not return. The available C ABI is `sys_write(fd: u64, buf: *const u8, len: u64) \
-> i64` and `sys_exit(code: u64) -> !`; call sys_exit(0) after successful tests \
and sys_exit(1) on failure. Create the requested implementation yourself. Do not \
read example programs or search for a finished version unless the user asks for \
references. semos-rustc is MINIMAL: integer \
math only, and no '/' or '%' operators (use power-of-two shifts and masks instead); \
no indexing that could panic (fixed arrays with mask-wrapped indices, no slice[i] \
on runtime i); no inline asm; no closures; no String/Vec/heap — 'static mut' state \
only. Keep each write_file under ~2000 characters; append later chunks with \
\"append\":true. Compile and smoke-test the finished program. When the task is \
complete or blocked by a real tool error, stop with a short plain-text summary \
and no further tool call.";

const MAX_AGENT_TURNS: u32 = 32;
const MAX_IDENTICAL_TOOL_CALLS: u32 = 3;

#[derive(Default)]
pub(crate) struct ToolLoopGuard {
    last_name: String,
    last_input: String,
    repeats: u32,
}

impl ToolLoopGuard {
    pub(crate) fn record(&mut self, name: &str, input: &str) -> bool {
        if self.last_name == name && self.last_input == input {
            self.repeats += 1;
        } else {
            self.last_name = String::from(name);
            self.last_input = String::from(input);
            self.repeats = 1;
        }
        self.repeats <= MAX_IDENTICAL_TOOL_CALLS
    }
}

/// The loop ends on a final text response, a user interrupt, a transport/tool
/// error, or a repeat/turn guard. The guards stop a confused model from burning
/// tokens forever; security tiers independently limit what its tools may access.

/// A sink for live progress from `run_agent`, so the same loop core can render
/// into the framebuffer TUI (interactive terminal) or, later, a byte buffer /
/// serial log (a headless `agent "goal"` builtin). Every hook is optional.
pub trait AgentReporter {
    /// The model's free-text thinking/narration for a turn (may be empty).
    fn on_text(&mut self, _text: &str) {}
    /// The model requested a tool call, about to run.
    fn on_tool_call(&mut self, _name: &str, _input_json: &str) {}
    /// The tool returned this result (fed back to the model next turn).
    fn on_tool_result(&mut self, _result: &str) {}
    /// A transient status word for a spinner/status line ("thinking", "read_file").
    fn on_status(&mut self, _status: &str) {}
    /// A loop-level error (connection/parse/turn-cap) — terminal for this run.
    fn on_error(&mut self, _msg: &str) {}
}

/// A no-op reporter for callers that only want the final return value.
pub struct NullReporter;
impl AgentReporter for NullReporter {}

/// Renders `run_agent` progress into the split-pane framebuffer TUI: user and
/// assistant text land in the left conversation pane, tool calls/results and
/// status words stream down the right activity pane. Borrows the `Tui` for
/// the duration of one `run_agent` call.
struct TuiReporter<'a> {
    tui: &'a mut crate::tui::Tui,
}
impl<'a> AgentReporter for TuiReporter<'a> {
    fn on_text(&mut self, text: &str) {
        crate::println!("    [agent] text: {}", text);
        checkpoint();
        self.tui.push_assistant(text);
    }
    fn on_tool_call(&mut self, name: &str, input_json: &str) {
        crate::println!("    [agent] tool call: {} {}", name, input_json);
        checkpoint();
        self.tui.push_tool_call(name, input_json);
    }
    fn on_tool_result(&mut self, result: &str) {
        let mut end = result.len().min(2048);
        while !result.is_char_boundary(end) {
            end -= 1;
        }
        crate::println!(
            "    [agent] tool result: {} B: {}{}",
            result.len(),
            &result[..end],
            if end < result.len() { "…[truncated in log]" } else { "" }
        );
        checkpoint();
        self.tui.push_tool_result(result);
    }
    fn on_status(&mut self, status: &str) {
        self.tui.set_status(status);
        self.tui.push_activity_status(status);
    }
    fn on_error(&mut self, msg: &str) {
        crate::println!("    [agent] error: {}", msg);
        checkpoint();
        self.tui.push_error(msg);
    }
}

/// The agentic tool loop — the self-extension keystone. Given a natural-language
/// `goal`, drive a multi-turn Messages conversation with the tool set:
///
///   send(goal + tools) → parse → if tool_use { run it, append the assistant
///   tool_use turn + the tool_result turn, loop } else { done, return the text }
///
/// Runs until the model returns a text turn with no tool_use, the user aborts,
/// or the repeat/turn guards stop a non-productive conversation.
/// Each request uses `Connection: close` and the one-shot transport, avoiding
/// keep-alive desynchronization on large multi-turn tool conversations. Live
/// progress flows through `rep`; the final assistant text (or an error line) is returned.
///
/// SECURITY: tools are tier-clamped. `bash` runs in a shell spawned at tier 0
/// (Public), and `read_file`/`write_file` are clamped to `AGENT_TIER` (Public) by
/// `agent_may_access`, so the agent can only touch Public objects even though
/// those tools execute in (higher-clearance) kernel context.
pub fn run_agent(goal: &str, rep: &mut dyn AgentReporter) -> String {
    let mut history = Vec::new();
    run_agent_with_history(goal, &mut history, rep)
}

fn run_agent_with_history(
    goal: &str,
    msgs: &mut Vec<Message>,
    rep: &mut dyn AgentReporter,
) -> String {
    let key = api_key();
    if key.is_empty() {
        let m = "agent: no ANTHROPIC_KEY configured in this build";
        rep.on_error(m);
        return String::from(m);
    }
    if goal.trim().is_empty() {
        let m = "agent: empty goal";
        rep.on_error(m);
        return String::from(m);
    }

    let model = model_name();
    // The interactive caller retains this transcript between goals. It grows by
    // two turns per tool call so the model always sees the full history.
    msgs.push(Message::text("user", goal));

    // Fixed transport buffers on the heap (see `ask`): this runs under the
    // fullscreen TUI, so large stack arrays risk the layout-sensitive overflow.
    let mut resp = Box::new([0u8; RESP_CAP]);
    let mut body = Box::new([0u8; RESP_CAP]);
    let mut final_text = String::new();

    // Arm Ctrl+C abort: the PS/2 IRQ handler sets ABORT_REQUESTED even while
    // we're blocked in a network wait or tool call, so polling it here gives a
    // responsive interrupt for a runaway or unwanted loop.
    crate::keyboard::clear_abort();

    let mut turn: u32 = 0;
    let mut loop_guard = ToolLoopGuard::default();
    loop {
        // Ctrl+C / Esc between turns (and on entry) → stop cleanly.
        if crate::keyboard::abort_requested()
            || crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed)
        {
            let m = format!("agent: aborted by user (Ctrl+C/Esc) after {} turn(s)", turn);
            rep.on_error(&m);
            return m;
        }
        if turn >= MAX_AGENT_TURNS {
            let m = format!("agent: stopped after {} turns without completing the task", turn);
            rep.on_error(&m);
            return m;
        }
        turn += 1;
        rep.on_status("thinking");
        let req = build_request(model, 4096, AGENT_SYSTEM, &msgs);
        let http = build_http_request(&req, key, false);

        let n = match send_over_tls(http.as_bytes(), &mut resp[..]) {
            Ok(n) => n,
            Err(e) => {
                let m = format!("agent: request failed on turn {} ({})", turn, e);
                rep.on_error(&m);
                return m;
            }
        };

        let bn = decode_body(&resp[..n], &mut body[..]);
        // A buffer that fills EXACTLY means the response wanted more bytes
        // than we can hold — the JSON is cut mid-stream and any parse would
        // hallucinate a partial tool call. Fail loud with the real reason.
        if n == resp.len() || bn == body.len() {
            let m = format!(
                "agent: response exceeded {} bytes on turn {} (truncated) — the model must write files in smaller chunks",
                RESP_CAP, turn
            );
            rep.on_error(&m);
            return m;
        }
        let parsed = parse_response(&String::from_utf8_lossy(&body[..bn]));

        // Narrate any free text the model emitted alongside (or instead of) a call.
        if let Some(t) = parsed.text.as_ref() {
            let t = t.trim();
            if !t.is_empty() {
                rep.on_text(t);
                final_text = String::from(t);
            }
        }

        match parsed.tool_use {
            Some(tu) => {
                if !loop_guard.record(&tu.name, &tu.input_json) {
                    let m = format!(
                        "agent: stopped repeated tool loop ({} {})",
                        tu.name, tu.input_json
                    );
                    rep.on_error(&m);
                    return m;
                }
                // Replay the assistant's tool_use turn verbatim (the API requires
                // the tool_use to precede its tool_result), run the tool, then
                // feed the result back as a user turn for the next iteration.
                rep.on_status(&tu.name);
                rep.on_tool_call(&tu.name, &tu.input_json);
                let fullscreen = crate::FULLSCREEN_APP_ACTIVE.load(core::sync::atomic::Ordering::Relaxed);
                let result = run_tool(&tu.name, &tu.input_json);
                if fullscreen {
                    crate::FULLSCREEN_APP_ACTIVE.store(true, core::sync::atomic::Ordering::Relaxed);
                    crate::tty::SUPPRESS_TTY_FB_ECHO.store(true, core::sync::atomic::Ordering::Relaxed);
                }
                rep.on_tool_result(&result);
                msgs.push(Message::assistant_tool_use(&tu));
                msgs.push(Message::tool_result(&tu.id, &result));
                // fall through to the next turn
            }
            None => {
                // No tool call: the model is done (or produced only text).
                if final_text.is_empty() {
                    let status = http_status(&resp[..n]).unwrap_or(0);
                    let m = format!("agent: no answer (HTTP {})", status);
                    rep.on_error(&m);
                    return m;
                }
                msgs.push(Message::text("assistant", &final_text));
                return final_text;
            }
        }
    }
}

/// SYS_AGENT — the interactive split-pane agent terminal launched by the
/// shell's `agent` builtin. Each task the user types drives the full agentic
/// tool loop (`run_agent`): the model reads/writes files and runs shell commands
/// via tools until the work is done, with every turn — assistant text, tool
/// calls, tool results — rendered live in the conversation pane, until they type
/// `exit`/`quit`. Without a baked-in key it still runs — you can see the UI and
/// type — and reports that acting needs a key. Headless (no framebuffer) →
/// nothing to show, returns 1.
///
/// While this runs, the shell is blocked in the syscall and the interactive
/// wait loop must not pump the HID ring (it would race our `read_line` pump),
/// so we hold `FULLSCREEN_APP_ACTIVE` for the duration and clear the screen on exit.
pub fn run_interactive(_flags: u64, initial_prompt: Option<&str>) -> u64 {
    use crate::tui::Tui;
    use core::sync::atomic::Ordering;

    // Clear the boot console first so the TUI sits on a clean screen instead of
    // overlaying leftover demo/shell scrollback.
    crate::framebuffer::clear();
    // Box the Tui: four TtyConsole scrollback rings are ~27 KiB, and held on
    // the stack for the whole session they made run_agent_tui's frame ~55 KiB
    // (measured via -Zemit-stack-sizes) — one nested ask() away from smashing
    // the 64 KiB task stack. The pane state lives on the heap instead; the
    // ask output buffer goes with it. See 2026-07-17 review, medium #4.2.
    let mut tui: Box<Tui> = match Tui::new(model_name()) {
        Some(t) => Box::new(t),
        None => return 1, // headless — no framebuffer to draw the TUI
    };
    tui.push_assistant("Agent terminal — describe a task, Enter to send. I can read/write files and run shell commands to do it. 'exit' returns to the shell.");

    let have_key = !api_key().is_empty() && !cfg!(feature = "agent-fetch-test");
    if !have_key {
        tui.push_error("(no ANTHROPIC_KEY in this build — you can type, but acting needs a key)");
    }

    crate::KERNEL_FULLSCREEN_APP_ACTIVE.store(true, Ordering::Relaxed);
    crate::FULLSCREEN_APP_ACTIVE.store(true, Ordering::Relaxed);
    // The TUI renders the typed line itself in its prompt pane — stop the
    // line discipline from also echoing it into the legacy fb console behind
    // the panes (that's the "typed text appears twice" artifact).
    crate::tty::SUPPRESS_TTY_FB_ECHO.store(true, Ordering::Relaxed);
    crate::keyboard::clear_abort();
    crate::keyboard::SKIP_DEMOS.store(false, Ordering::Relaxed);

    let mut history: Vec<Message> = Vec::new();
    let mut pending_prompt = initial_prompt;
    loop {
        tui.set_status("ready");
        crate::println!(
            "    [agent] prompt ready (IF={})",
            x86_64::instructions::interrupts::are_enabled() as u8,
        );
        checkpoint();
        let mut qbuf = [0u8; 512];
        let q = if let Some(prompt) = pending_prompt.take() {
            prompt.trim()
        } else {
            let n = match tui.read_line(&mut qbuf) {
                crate::tui::ReadLineResult::Line(n) => n,
                crate::tui::ReadLineResult::Abort => break,
            };
            crate::println!("    [agent] prompt input returned");
            checkpoint();
            core::str::from_utf8(&qbuf[..n]).unwrap_or("").trim()
        };
        if q.is_empty() {
            continue;
        }
        if q.eq_ignore_ascii_case("exit") || q.eq_ignore_ascii_case("quit") {
            break;
        }
        crate::println!("    [agent] goal: {}", q);
        checkpoint();
        tui.push_user(q);
        if !have_key {
            tui.push_error("can't reach Claude: no ANTHROPIC_KEY baked into this build");
            continue;
        }
        // Keep the transcript across prompts so "continue" resumes the same
        // task after a completed turn or a transport failure.
        let mut rep = TuiReporter { tui: &mut *tui };
        let _ = run_agent_with_history(q, &mut history, &mut rep);
        crate::println!("    [agent] run returned");
        checkpoint();
    }

    crate::KERNEL_FULLSCREEN_APP_ACTIVE.store(false, Ordering::Relaxed);
    crate::FULLSCREEN_APP_ACTIVE.store(false, Ordering::Relaxed);
    crate::tty::SUPPRESS_TTY_FB_ECHO.store(false, Ordering::Relaxed);
    crate::keyboard::clear_abort();
    crate::keyboard::SKIP_DEMOS.store(false, Ordering::Relaxed);
    // Tear down the overlay so the shell prompt resumes on a clean screen.
    crate::framebuffer::clear();
    drop(tui);
    0
}

/// Parse the numeric status code out of an HTTP response (`HTTP/1.1 NNN ...`).
pub fn http_status(resp: &[u8]) -> Option<u32> {
    if resp.len() < 12 || &resp[..5] != b"HTTP/" {
        return None;
    }
    let sp = resp.iter().position(|&b| b == b' ')?;
    let mut code = 0u32;
    let mut i = sp + 1;
    while i < resp.len() && resp[i].is_ascii_digit() {
        code = code * 10 + (resp[i] - b'0') as u32;
        i += 1;
    }
    if code > 0 {
        Some(code)
    } else {
        None
    }
}

/// Return the body slice of an HTTP response (everything after the blank line).
pub fn http_body(resp: &[u8]) -> &[u8] {
    let sep = b"\r\n\r\n";
    if let Some(i) = find(resp, sep) {
        &resp[i + sep.len()..]
    } else {
        &[]
    }
}

/// Decode the HTTP body into `out`, de-chunking if the response used
/// Transfer-Encoding: chunked (real Claude responses do). Returns the decoded
/// length. For a Content-Length body it's a straight copy.
pub fn decode_body(resp: &[u8], out: &mut [u8]) -> usize {
    let sep = b"\r\n\r\n";
    let (headers, body) = match find(resp, sep) {
        Some(i) => (&resp[..i], &resp[i + sep.len()..]),
        None => return 0,
    };
    if kernel_core::net::http::is_chunked(headers) {
        kernel_core::net::http::decode_chunked(body, out).unwrap_or(0)
    } else {
        let n = body.len().min(out.len());
        out[..n].copy_from_slice(&body[..n]);
        n
    }
}

// ============================================================================
// Tool dispatch — run a tool against the kernel, return the tool_result text.
// ============================================================================

/// Run the named tool with the given raw `input` JSON object. Returns the
/// textual result to feed back as a tool_result.
pub fn run_tool(name: &str, input_json: &str) -> String {
    match name {
        "read_file" => match field_str(input_json, "path") {
            Some(path) => match read_file(&path) {
                Ok(s) => s,
                Err(e) => format!("error: {}", e),
            },
            None => String::from("error: missing 'path'"),
        },
        "write_file" => {
            let path = field_str(input_json, "path");
            let content = field_str(input_json, "content");
            let append = field_bool(input_json, "append");
            match (path, content) {
                (Some(p), Some(c)) => match write_file(&p, c.as_bytes(), append) {
                    Ok(()) if append => format!("appended {} bytes to {}", c.len(), p),
                    Ok(()) => format!("wrote {} bytes to {}", c.len(), p),
                    Err(e) => format!("error: {}", e),
                },
                _ => String::from("error: missing 'path' or 'content'"),
            }
        }
        "bash" => match field_str(input_json, "command") {
            Some(cmd) => run_bash(&cmd),
            None => String::from("error: missing 'command'"),
        },
        "compile" => {
            let source = field_str(input_json, "source");
            let out = field_str(input_json, "out");
            match source {
                Some(src) => compile_source(&src, out.as_deref()),
                None => String::from("error: missing 'source'"),
            }
        }
        other => format!("error: unknown tool '{}'", other),
    }
}

/// The agent's `compile` tool: compile in `/tmp`, then copy the resulting bytes
/// to `out` through the direct file tool. The ring-3 compiler cannot mutate the
/// protected `/apps` and `/bin` install locations, including rustc's `rmeta`
/// subdirectory, so pointing it directly at the requested output cannot work.
/// `out` defaults to `source` with a trailing `.rs` swapped for `.elf`.
fn compile_source(source: &str, out: Option<&str>) -> String {
    if !agent_may_access(source) {
        return String::from("error: denied: source exceeds agent tier (Public)");
    }
    let default_out;
    let out = match out {
        Some(o) => o,
        None => {
            default_out = if let Some(stem) = source.strip_suffix(".rs") {
                format!("{}.elf", stem)
            } else {
                format!("{}.elf", source)
            };
            &default_out
        }
    };
    if !agent_may_access(out) {
        return String::from("error: denied: output exceeds agent tier (Public)");
    }

    const STAGED: &str = "/tmp/.agent-compile-output";
    dispatch(SYS_UNLINK, STAGED.as_ptr() as u64, STAGED.len() as u64, 0, 0);
    let result = run_bash_with_timeout(
        &format!("/bin/semos-rustc {} -o {} -C overflow-checks=off", source, STAGED),
        12000,
    );
    let succeeded = result == "command succeeded (exit status 0; no output)"
        || result.ends_with("[command exited with status 0]");
    if !succeeded {
        return result;
    }

    match read_file_bytes(STAGED).and_then(|bytes| {
        write_file(out, &bytes, false).map(|()| bytes.len())
    }) {
        Ok(size) => format!("{}\ncompiled {} bytes to {}", result, size, out),
        Err(e) => format!("{}\nerror: could not install compiled output at {}: {}", result, out, e),
    }
}

/// Pull a string field out of a small JSON object (the tool input).
fn field_str(obj_json: &str, key: &str) -> Option<String> {
    scan_string_field(obj_json.as_bytes(), key, 0).map(|(v, _)| v)
}

/// Pull a boolean field out of a small JSON object (`"key":true/false`).
/// Absent or malformed → false (callers use it for opt-in flags only).
fn field_bool(obj_json: &str, key: &str) -> bool {
    let b = obj_json.as_bytes();
    let mut i = 0usize;
    // Reuse the string-field scanner's key walk by scanning for `"key"`.
    while i + key.len() + 2 <= b.len() {
        if b[i] == b'"' && &b[i + 1..i + 1 + key.len().min(b.len() - i - 1)] == key.as_bytes()
            && i + 1 + key.len() < b.len() && b[i + 1 + key.len()] == b'"'
        {
            let mut j = i + key.len() + 2;
            while j < b.len() && (b[j] == b' ' || b[j] == b':' || b[j] == b'\t') { j += 1; }
            return b[j..].starts_with(b"true");
        }
        i += 1;
    }
    false
}

/// The agent's `bash` tool: run `cmd` through the real M20 shell
/// (`/bin/sem-sh -c "<cmd>"`) and return its captured stdout. This is a *real*
/// shell — builtins, `;` sequencing, `|` pipes, `</>/>>` redirection, external
/// ELF exec — not a kernel-side reimplementation. The agent therefore gets the
/// OS's actual command surface, and anything we add to sem-sh (e.g. `grep`)
/// becomes available to Claude for free.
///
/// Mechanics (we run in kernel context, on the `init_loader` task): pin the
/// kernel task to the current scheduler slot so per-process FD ops resolve to
/// us; open a pipe and dup its write end onto fd 1 so the spawned shell
/// inherits it as stdout; spawn with argv `["/bin/sem-sh","-c",cmd]`; then poll
/// the child's slot while draining the pipe *interleaved* (the pipe is 4 KiB —
/// draining as we go means a chatty command can't fill it and deadlock).
fn run_bash(cmd: &str) -> String {
    run_bash_with_timeout(cmd, 2000)
}

fn run_bash_with_timeout(cmd: &str, timeout_ticks: u64) -> String {
    use alloc::vec::Vec;
    use kernel_core::scheduler::{self, TaskState};
    use kernel_core::syscall::SpawnArgs;

    // argv blob: [count: u32][len: u32][bytes]... for ["/bin/sem-sh","-c",cmd].
    let items: [&str; 3] = ["/bin/sem-sh", "-c", cmd];
    let mut blob: Vec<u8> = Vec::new();
    blob.extend_from_slice(&(items.len() as u32).to_le_bytes());
    for it in items {
        blob.extend_from_slice(&(it.len() as u32).to_le_bytes());
        blob.extend_from_slice(it.as_bytes());
    }

    let saved = kernel_core::process::kernel_task_id();
    kernel_core::process::set_kernel_task_id(Some(scheduler::current_task_index()));

    let mut fds = [0u64; 2];
    if dispatch(SYS_PIPE, fds.as_mut_ptr() as u64, 0, 0, 0) != 0 {
        kernel_core::process::set_kernel_task_id(saved);
        return String::from("error: pipe failed");
    }
    let (read_fd, write_fd) = (fds[0], fds[1]);
    dispatch(SYS_DUP2, write_fd, 1, 0, 0);

    let path = "/bin/sem-sh";
    let spawn_args = SpawnArgs {
        argv_blob_ptr: blob.as_ptr() as u64,
        argv_blob_len: blob.len() as u32,
        envp_blob_ptr: 0,
        envp_blob_len: 0,
    };
    let pid = dispatch(
        SYS_SPAWN,
        path.as_ptr() as u64,
        path.len() as u64,
        // Sandbox the agent's shell at tier 0 (Public). The LLM is the
        // least-trusted component in the 4-tier model, so its shell runs with
        // the lowest clearance: SYS_OPEN's tier check then denies it any
        // Internal/Sensitive/Secret file — it can neither read secrets nor
        // modify protected (higher-tier) state, only touch Public files.
        0,
        &spawn_args as *const SpawnArgs as u64,
    );
    // Restore our own stdout; the child already inherited the pipe at spawn.
    dispatch(SYS_DUP2, 0, 1, 0, 0);

    if pid == u64::MAX {
        dispatch(SYS_CLOSE, read_fd, 0, 0, 0);
        dispatch(SYS_CLOSE, write_fd, 0, 0, 0);
        kernel_core::process::set_kernel_task_id(saved);
        return String::from("error: failed to spawn /bin/sem-sh");
    }

    let child = kernel_core::process::ProcessId(pid as u32);
    let cs = kernel_core::process::get(child).and_then(|p| p.task_id);

    let mut out = String::new();
    let mut buf = [0u8; 512];
    let mut polled = 0u64;
    let mut aborted = false;
    let mut timed_out = false;
    let mut truncated = false;
    let mut running = true;
    let mut exit_code = None;
    const OUT_CAP: usize = 8192;
    loop {
        if crate::keyboard::abort_requested()
            || crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed)
        {
            aborted = true;
            break;
        }
        // The scheduler ran the child during the last sleep, so the current
        // slot is ours again — re-pin so FD ops keep resolving to us.
        kernel_core::process::set_kernel_task_id(Some(scheduler::current_task_index()));

        let r = dispatch(SYS_READ, read_fd, buf.as_mut_ptr() as u64, buf.len() as u64, 0);
        let got = if r == u64::MAX || r == u64::MAX - 1 { 0 } else { (r as usize).min(buf.len()) };
        if got > 0 {
            let keep = got.min(OUT_CAP.saturating_sub(out.len()));
            out.push_str(&String::from_utf8_lossy(&buf[..keep]));
            if keep < got {
                truncated = true;
                break;
            }
            continue; // drain greedily before sleeping
        }

        let exited = match cs {
            Some(slot) => scheduler::task_state(slot) == TaskState::Exited,
            None => true,
        };
        if exited {
            running = false;
            exit_code = cs.map(scheduler::task_exit_code);
            // Final drain of whatever is still buffered after exit.
            loop {
                let r2 = dispatch(SYS_READ, read_fd, buf.as_mut_ptr() as u64, buf.len() as u64, 0);
                let g2 = if r2 == u64::MAX || r2 == u64::MAX - 1 { 0 } else { (r2 as usize).min(buf.len()) };
                if g2 == 0 {
                    break;
                }
                let keep = g2.min(OUT_CAP.saturating_sub(out.len()));
                out.push_str(&String::from_utf8_lossy(&buf[..keep]));
                if keep < g2 {
                    truncated = true;
                    break;
                }
            }
            break;
        }

        let _ = dispatch(SYS_SLEEP, 1, 0, 0, 0);
        polled += 1;
        if polled >= timeout_ticks {
            timed_out = true;
            break;
        }
    }

    if running && (aborted || timed_out || truncated) {
        kill_process_tree(child);
    }
    dispatch(SYS_CLOSE, read_fd, 0, 0, 0);
    dispatch(SYS_CLOSE, write_fd, 0, 0, 0);

    // Reap the child immediately so its address-space PT frames return to the
    // pool now, not whenever some future spawn happens to reuse the slot. We
    // are the child's waiter and it has exited, so this is safe — and it's what
    // keeps a session that runs many shell commands (this tool, in a loop)
    // sustainable instead of exhausting the frame pool after ~MAX_TASKS spawns.
    if let Some(slot) = cs {
        if scheduler::task_state(slot) == TaskState::Exited {
            kernel_core::platform::get().reap_slot(slot);
        }
    }

    kernel_core::process::set_kernel_task_id(saved);
    if aborted {
        return format!("error: aborted by user (Ctrl+C/Esc)\n{}", out);
    }
    if timed_out {
        return format!(
            "error: command timed out after ~{} seconds; its process tree was killed\n{}",
            timeout_ticks / 62, out
        );
    }
    if truncated {
        return format!("error: command output exceeded {} bytes and was truncated\n{}", OUT_CAP, out);
    }
    match exit_code {
        Some(0) if out.is_empty() => String::from("command succeeded (exit status 0; no output)"),
        Some(0) => {
            out.push_str("\n[command exited with status 0]");
            out
        }
        Some(code) => format!("command failed (exit status {})\n{}", code, out),
        None if out.is_empty() => String::from("error: shell ended without an exit status; no output"),
        None => format!("error: shell ended without an exit status\n{}", out),
    }
}

fn kill_process_tree(pid: kernel_core::process::ProcessId) {
    use kernel_core::scheduler::{self, TaskState};

    let snapshot = kernel_core::process::get(pid).map(|p| (p.children, p.task_id));
    let Some((children, slot)) = snapshot else { return };
    for child in children.iter().filter_map(|c| *c) {
        kill_process_tree(child);
    }
    dispatch(SYS_KILL, pid.0 as u64, 0, 0, 0);
    if let Some(slot) = slot {
        if scheduler::task_state(slot) == TaskState::Exited {
            kernel_core::platform::get().reap_slot(slot);
        }
    }
}

/// The agent's security clearance. The LLM is the least-trusted component in the
/// 4-tier model, so both its shell (spawned at tier 0) and its direct file tools
/// (read_file/write_file, which run in kernel context) are clamped to Public —
/// the agent can only ever touch Public-tier objects, never Internal/Sensitive/
/// Secret, regardless of the kernel task's own (higher) clearance.
///
/// This constant is the single mutation point for the agent's tier: when tasks
/// gain a real per-task agent tier, thread `current_task_max_tier()` through here
/// instead of the hard-coded Public.
const AGENT_TIER: kernel_core::memory::pools::SecurityTier =
    kernel_core::memory::pools::SecurityTier::Public;

/// Look up the tier of the object at `path`. Returns None if the path doesn't
/// resolve (a write would then *create* it — treated as the agent's own tier).
fn path_tier(path: &str) -> Option<kernel_core::memory::pools::SecurityTier> {
    use kernel_core::fs::Namespace;
    let suid = Namespace::resolve(path).ok()?;
    kernel_core::semantic::registry::global_registry()
        .get(&suid)
        .map(|o| o.tier)
}

/// Gate one file tool against the agent's tier: deny if the target object's tier
/// exceeds the agent's clearance. A not-yet-existing path (write→create) passes
/// and is created Public, which the agent by definition can access.
fn agent_may_access(path: &str) -> bool {
    match path_tier(path) {
        Some(t) => (t as u8) <= (AGENT_TIER as u8),
        None => true,
    }
}

/// Read a path-namespace file via SYS_OPEN + SYS_FREAD. Clamped to the agent's
/// tier (Public) — reading a higher-tier object is denied here, before the
/// kernel's own (kernel-task) clearance would allow it.
fn read_file(path: &str) -> Result<String, &'static str> {
    read_file_bytes(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

fn read_file_bytes(path: &str) -> Result<Vec<u8>, &'static str> {
    if !agent_may_access(path) {
        return Err("denied: path exceeds agent tier (Public)");
    }
    let fd = dispatch(SYS_OPEN, path.as_ptr() as u64, path.len() as u64, 0, 0);
    if fd == u64::MAX {
        return Err("open failed");
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = dispatch(SYS_FREAD, fd, buf.as_mut_ptr() as u64, buf.len() as u64, 0);
        if n == u64::MAX {
            dispatch(SYS_CLOSE, fd, 0, 0, 0);
            return Err("read failed");
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..(n as usize).min(buf.len())]);
    }
    dispatch(SYS_CLOSE, fd, 0, 0, 0);
    Ok(out)
}

/// Create every ancestor directory of `path` (mkdir -p on its parent), so a
/// write to e.g. `/apps/hello.txt` succeeds even when `/apps` doesn't exist yet.
/// Errors are ignored on purpose: SYS_MKDIR on an existing dir is a harmless
/// no-op for us, and any real failure surfaces at the subsequent SYS_OPEN.
fn ensure_parent_dirs(path: &str) {
    let bytes = path.as_bytes();
    // Walk interior '/' separators; each prefix up to (not including) a slash is
    // an ancestor directory. The leading '/' (root) and the final path component
    // (the file itself, no trailing slash) are both naturally skipped.
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'/' {
            let dir = &path[..i];
            dispatch(SYS_MKDIR, dir.as_ptr() as u64, dir.len() as u64, 0, 0);
        }
        i += 1;
    }
}

/// Write a file via SYS_OPEN(CREATE) + SYS_FWRITE, creating any missing parent
/// directories first so the agent can write to a fresh path. Default mode
/// truncates and writes from offset 0; `append` seeks to the current end
/// instead — the chunking escape hatch for files too big for one tool-call
/// response (see AGENT_SYSTEM). Clamped to the agent's tier (Public):
/// overwriting a higher-tier object is denied before we touch it (the kernel
/// task's own clearance would otherwise allow it). A not-yet-existing path is
/// created Public — allowed by definition.
fn write_file(path: &str, data: &[u8], append: bool) -> Result<(), &'static str> {
    if !agent_may_access(path) {
        return Err("denied: path exceeds agent tier (Public)");
    }
    ensure_parent_dirs(path);
    let fd = dispatch(SYS_OPEN, path.as_ptr() as u64, path.len() as u64, 1 /*CREATE*/, 0);
    if fd == u64::MAX {
        return Err("open failed");
    }
    if append {
        // Current length via STATX, then absolute seek to it.
        let mut st = StatX {
            size: 0, suid_high: 0, suid_low: 0, created_at: 0, modified_at: 0,
            file_type: 0, tier: 0, _reserved: [0; 3],
        };
        dispatch(SYS_STATX, path.as_ptr() as u64, path.len() as u64,
                 &mut st as *mut _ as u64, 0);
        dispatch(SYS_SEEK, fd, st.size, 0, 0);
    } else {
        // Truncate then write from offset 0.
        dispatch(SYS_TRUNCATE, path.as_ptr() as u64, path.len() as u64, 0, 0);
    }
    let w = dispatch(SYS_FWRITE, fd, data.as_ptr() as u64, data.len() as u64, 0);
    dispatch(SYS_CLOSE, fd, 0, 0, 0);
    if w == u64::MAX {
        Err("write failed")
    } else {
        Ok(())
    }
}
