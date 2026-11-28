//! WebFetch: download a URL and return its content as readable text.
//!
//! HTML is reduced to text with light Markdown structure (headings, list
//! items, links); text, JSON and XML are returned as-is. Binary responses are
//! refused. Each fetch goes through the file security manager's permission
//! check, since a fetch can send data (in the URL) to any host.

use crate::security::FileSecurityManager;
use crate::tools::types::{Tool, ToolCall, ToolResult};
use anyhow::Result;
use futures_util::StreamExt;
use log::debug;
use regex::Regex;
use serde_json::json;
use std::sync::LazyLock;
use std::time::Duration;

const DEFAULT_MAX_CHARS: usize = 50_000;
const MAX_MAX_CHARS: usize = 200_000;
/// Largest response body that is downloaded.
const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(concat!("flexorama/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("build web fetch client")
});

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid regex")
}

static RE_DROP_BLOCKS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        "script", "style", "noscript", "svg", "template", "iframe", "head",
    ]
    .iter()
    .map(|t| re(&format!(r"(?is)<{t}\b[^>]*>.*?</{t}\s*>")))
    .collect()
});
static RE_COMMENT: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<!--.*?-->"));
static RE_TITLE: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<title\b[^>]*>(.*?)</title\s*>"));
static RE_HEADING: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?is)<h([1-6])\b[^>]*>(.*?)</h[1-6]\s*>"));
static RE_LINK: LazyLock<Regex> =
    LazyLock::new(|| re(r#"(?is)<a\b[^>]*?href\s*=\s*["']([^"']*)["'][^>]*>(.*?)</a\s*>"#));
static RE_PRE: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)<pre\b[^>]*>(.*?)</pre\s*>"));
static RE_LI: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)<li\b[^>]*>"));
static RE_BREAK: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"(?i)<br\s*/?>|</?(p|div|section|article|header|footer|nav|main|aside|ul|ol|table|tr|blockquote|dl|dt|dd|figure|form)\b[^>]*>",
    )
});
static RE_CELL: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)</t[dh]\s*>"));
static RE_TAG: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)<[^>]*>"));
static RE_ENTITY: LazyLock<Regex> =
    LazyLock::new(|| re(r"&(#[0-9]+|#[xX][0-9a-fA-F]+|[a-zA-Z]+);"));
static RE_SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"[ \t\u{a0}]+"));
static RE_BLANK_LINES: LazyLock<Regex> = LazyLock::new(|| re(r"\n{3,}"));

fn decode_entities(text: &str) -> String {
    RE_ENTITY
        .replace_all(text, |caps: &regex::Captures| {
            let name = &caps[1];
            let decoded = if let Some(num) = name.strip_prefix("#x").or(name.strip_prefix("#X")) {
                u32::from_str_radix(num, 16).ok().and_then(char::from_u32)
            } else if let Some(num) = name.strip_prefix('#') {
                num.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                match name {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    "mdash" => Some('—'),
                    "ndash" => Some('–'),
                    "hellip" => Some('…'),
                    "copy" => Some('©'),
                    "rsquo" => Some('’'),
                    "lsquo" => Some('‘'),
                    "rdquo" => Some('”'),
                    "ldquo" => Some('“'),
                    _ => None,
                }
            };
            decoded
                .map(|c| c.to_string())
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned()
}

fn strip_tags(fragment: &str) -> String {
    RE_TAG.replace_all(fragment, "").into_owned()
}

/// Convert an HTML document into readable text with light Markdown markup.
pub fn html_to_text(html: &str) -> String {
    let title = RE_TITLE
        .captures(html)
        .map(|c| decode_entities(strip_tags(&c[1]).trim()))
        .filter(|t| !t.is_empty());

    let mut s = RE_COMMENT.replace_all(html, "").into_owned();
    for block in RE_DROP_BLOCKS.iter() {
        s = block.replace_all(&s, "").into_owned();
    }

    // Preserve preformatted blocks: protect their newlines from whitespace
    // collapsing by turning them into fenced code.
    s = RE_PRE
        .replace_all(&s, |c: &regex::Captures| {
            let body = strip_tags(&c[1])
                .replace('\n', "\u{0}")
                .replace(' ', "\u{1}")
                .replace('\t', "\u{2}");
            format!("\n```\u{0}{}\u{0}```\n", body)
        })
        .into_owned();

    s = RE_HEADING
        .replace_all(&s, |c: &regex::Captures| {
            let level: usize = c[1].parse().unwrap_or(1);
            let text = strip_tags(&c[2]);
            format!("\n\n{} {}\n\n", "#".repeat(level), text.trim())
        })
        .into_owned();

    s = RE_LINK
        .replace_all(&s, |c: &regex::Captures| {
            let href = c[1].trim();
            let text = strip_tags(&c[2]);
            let text = text.trim();
            if href.is_empty() || href.starts_with('#') || href.starts_with("javascript:") {
                text.to_string()
            } else if text.is_empty() {
                String::new()
            } else {
                format!("[{}]({})", text, href)
            }
        })
        .into_owned();

    s = RE_LI.replace_all(&s, "\n- ").into_owned();
    s = RE_CELL.replace_all(&s, " | ").into_owned();
    s = RE_BREAK.replace_all(&s, "\n").into_owned();
    s = strip_tags(&s);
    s = decode_entities(&s);

    // Collapse whitespace line by line, then restore preformatted newlines.
    let lines: Vec<String> = s
        .lines()
        .map(|l| RE_SPACES.replace_all(l, " ").trim().to_string())
        .collect();
    let mut text = lines.join("\n");
    text = RE_BLANK_LINES.replace_all(&text, "\n\n").into_owned();
    let text = text
        .replace('\u{0}', "\n")
        .replace('\u{1}', " ")
        .replace('\u{2}', "\t")
        .trim()
        .to_string();

    match title {
        Some(t) if !text.starts_with(&format!("# {}", t)) => format!("Title: {}\n\n{}", t, text),
        _ => text,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => (text[..idx].to_string(), true),
        None => (text.to_string(), false),
    }
}

fn is_textual(content_type: &str) -> bool {
    let ct = content_type.to_ascii_lowercase();
    ct.is_empty()
        || ct.starts_with("text/")
        || ct.contains("json")
        || ct.contains("xml")
        || ct.contains("javascript")
        || ct.contains("yaml")
        || ct.contains("toml")
}

fn error(call: &ToolCall, content: String) -> ToolResult {
    ToolResult {
        tool_use_id: call.id.clone(),
        content,
        is_error: true,
    }
}

pub async fn web_fetch(
    call: &ToolCall,
    file_security_manager: &mut FileSecurityManager,
    yolo_mode: bool,
) -> Result<ToolResult> {
    let url_arg = extract_string_arg!(call, "url").trim().to_string();
    let max_chars = call
        .arguments
        .get("max_chars")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_MAX_CHARS)
        .min(MAX_MAX_CHARS);

    debug!("TOOL CALL: WebFetch('{}')", url_arg);

    let url = match reqwest::Url::parse(&url_arg) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => u,
        Ok(u) => {
            return Ok(error(
                call,
                format!(
                    "Unsupported URL scheme '{}': only http and https are allowed",
                    u.scheme()
                ),
            ))
        }
        Err(e) => return Ok(error(call, format!("Invalid URL '{}': {}", url_arg, e))),
    };

    if let Some(denied) = crate::tools::security_utils::check_file_security(
        "WebFetch",
        std::path::Path::new(url.as_str()),
        call.id.clone(),
        file_security_manager,
        yolo_mode,
    )
    .await?
    {
        return Ok(denied);
    }

    let response = match CLIENT.get(url.clone()).send().await {
        Ok(r) => r,
        Err(e) => return Ok(error(call, format!("Error fetching {}: {}", url, e))),
    };

    let status = response.status();
    let final_url = response.url().clone();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    if !is_textual(&content_type) {
        return Ok(error(
            call,
            format!(
                "{} returned non-text content ({}), which WebFetch cannot display.",
                final_url, content_type
            ),
        ));
    }

    let mut body = Vec::new();
    let mut body_truncated = false;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                let room = MAX_BODY_BYTES - body.len();
                if bytes.len() > room {
                    body.extend_from_slice(&bytes[..room]);
                    body_truncated = true;
                    break;
                }
                body.extend_from_slice(&bytes);
            }
            Err(e) => {
                return Ok(error(
                    call,
                    format!("Error reading body of {}: {}", final_url, e),
                ))
            }
        }
    }

    let raw = String::from_utf8_lossy(&body);
    let is_html = content_type.to_ascii_lowercase().contains("html")
        || (content_type.is_empty()
            && raw
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("<!doctype html"));
    let text = if is_html {
        html_to_text(&raw)
    } else {
        raw.into_owned()
    };
    let (text, truncated) = truncate_chars(&text, max_chars);

    let mut content = format!("URL: {}\nStatus: {}\n", final_url, status);
    if final_url != url {
        content.push_str(&format!("(redirected from {})\n", url));
    }
    if !content_type.is_empty() {
        content.push_str(&format!("Content-Type: {}\n", content_type));
    }
    content.push('\n');
    content.push_str(&text);
    if truncated || body_truncated {
        content.push_str(&format!(
            "\n\n[Content truncated at {} characters{}. Pass a larger max_chars (up to {}) to see more.]",
            max_chars,
            if body_truncated { " (body exceeded 5 MB download limit)" } else { "" },
            MAX_MAX_CHARS
        ));
    }

    Ok(ToolResult {
        tool_use_id: call.id.clone(),
        content,
        is_error: !status.is_success(),
    })
}

pub fn web_fetch_sync(
    call: ToolCall,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult>> + Send>> {
    Box::pin(async move {
        let mut manager =
            crate::security::FileSecurityManager::new(crate::security::FileSecurity::default());
        web_fetch(&call, &mut manager, false).await
    })
}

pub fn web_fetch_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "url": {
                "type": "string",
                "description": "The http(s) URL to fetch"
            },
            "max_chars": {
                "type": "integer",
                "description": "Maximum characters of content to return (default 50000, max 200000)"
            }
        },
        "required": ["url"]
    })
}

pub const WEB_FETCH_DESCRIPTION: &str = "Fetch a web page or other text resource over http(s) and return its content. HTML is converted to readable text with headings, lists and links preserved; JSON, XML and plain text are returned as-is.";

pub fn create_web_fetch_tool(
    file_security_manager: std::sync::Arc<tokio::sync::RwLock<FileSecurityManager>>,
    yolo_mode: bool,
) -> Tool {
    Tool {
        name: "WebFetch".to_string(),
        description: WEB_FETCH_DESCRIPTION.to_string(),
        input_schema: web_fetch_schema(),
        handler: Box::new(move |call: ToolCall| {
            let file_security_manager = file_security_manager.clone();
            Box::pin(async move {
                let mut manager = file_security_manager.write().await;
                web_fetch(&call, &mut manager, yolo_mode).await
            })
        }),
        metadata: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_html_structure() {
        let html = r##"<!doctype html><html><head><title>My Page</title>
            <style>body { color: red }</style></head>
            <body><script>alert(1)</script>
            <h1>Hello &amp; welcome</h1>
            <p>Some   <b>bold</b> text.<br>Next line</p>
            <ul><li>one</li><li>two</li></ul>
            <a href="https://example.com/x">a link</a>
            <a href="#top">top</a>
            <pre>fn main() {
    println!("hi");
}</pre>
            </body></html>"##;
        let text = html_to_text(html);
        assert!(text.starts_with("Title: My Page"), "{}", text);
        assert!(text.contains("# Hello & welcome"), "{}", text);
        assert!(text.contains("Some bold text.\nNext line"), "{}", text);
        assert!(text.contains("- one\n"), "{}", text);
        assert!(text.contains("[a link](https://example.com/x)"), "{}", text);
        assert!(text.contains("top"));
        assert!(text.contains("    println!(\"hi\");"), "{}", text);
        assert!(!text.contains("alert"));
        assert!(!text.contains("color: red"));
        assert!(!text.contains("\n\n\n"));
    }

    #[test]
    fn decodes_numeric_entities() {
        assert_eq!(decode_entities("&#65;&#x42;&lt;&bogus;"), "AB<&bogus;");
    }

    #[test]
    fn truncates_on_char_boundary() {
        let (t, cut) = truncate_chars("héllo", 2);
        assert_eq!(t, "hé");
        assert!(cut);
        let (t, cut) = truncate_chars("hi", 10);
        assert_eq!(t, "hi");
        assert!(!cut);
    }

    #[test]
    fn textual_content_types() {
        assert!(is_textual("text/html; charset=utf-8"));
        assert!(is_textual("application/json"));
        assert!(is_textual("application/rss+xml"));
        assert!(!is_textual("image/png"));
        assert!(!is_textual("application/octet-stream"));
    }

    #[tokio::test]
    async fn rejects_non_http_schemes() {
        let call = ToolCall {
            id: "1".into(),
            name: "WebFetch".into(),
            arguments: json!({ "url": "file:///etc/passwd" }),
        };
        let mut mgr = FileSecurityManager::new(crate::security::FileSecurity::default());
        let result = web_fetch(&call, &mut mgr, true).await.unwrap();
        assert!(result.is_error);
        assert!(result.content.contains("Unsupported URL scheme"));
    }

    #[tokio::test]
    async fn fetches_from_local_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let body = "<html><body><h2>Docs</h2><p>Hi there</p></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let call = ToolCall {
            id: "1".into(),
            name: "WebFetch".into(),
            arguments: json!({ "url": format!("http://{}/", addr) }),
        };
        let mut mgr = FileSecurityManager::new(crate::security::FileSecurity::default());
        let result = web_fetch(&call, &mut mgr, true).await.unwrap();
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("## Docs"), "{}", result.content);
        assert!(result.content.contains("Hi there"));
    }
}
