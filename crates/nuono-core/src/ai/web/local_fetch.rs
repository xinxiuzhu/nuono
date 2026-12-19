//! 本机网页正文抓取（安全 HTTP 直连与内置 Obscura 无头浏览器）以及轻量 HTML 解析。
use super::{WebError, WebErrorCode, WebProxyMode, WebResult, WebSettings, http};
use futures::StreamExt;
use nuono_plugin::{
    PluginTaskScope,
    browser::{BrowserContent, BrowserRequest, BrowserWaitUntil, PluginBrowser},
};
use reqwest::{
    Method,
    header::{ACCEPT, CONTENT_TYPE, LOCATION, USER_AGENT},
};
use std::{sync::Arc, time::Duration};
use url::Url;

const BROWSER_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 通过本机安全 HTTP 客户端直连抓取公开网页并提取标题与正文。
/// 每次跳转都会重新走公网 URL 校验与 DNS 锁定，杜绝 SSRF。
pub(super) async fn fetch_local_http(
    initial: &Url,
    settings: &WebSettings,
) -> Result<WebResult, WebError> {
    let mut url = initial.clone();
    for hop in 0..=5 {
        url = http::public_url(url.as_str())?;
        let client = http::pinned_client(&url, settings).await?;
        let response = client
            .request(Method::GET, url.clone())
            .header(USER_AGENT, BROWSER_UA)
            .header(
                ACCEPT,
                "text/html,application/xhtml+xml,text/plain,text/markdown;q=0.9,*/*;q=0.5",
            )
            .send()
            .await
            .map_err(http::request_error)?;

        if response.status().is_redirection() {
            if hop == 5 {
                return Err(WebError::new(WebErrorCode::Redirect));
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| WebError::new(WebErrorCode::Redirect))?;
            url = http::redirect_target(&url, location)?;
            continue;
        }
        if !response.status().is_success() {
            // 本机直连不携带 API 密钥，目标站点返回 401/403 属于站点拒绝抓取（反爬/需登录），不应误报为「密钥无效」。
            let code = match response.status().as_u16() {
                408 | 504 => WebErrorCode::Timeout,
                429 => WebErrorCode::RateLimited,
                _ => WebErrorCode::Http,
            };
            return Err(WebError::new(code));
        }
        if response
            .content_length()
            .is_some_and(|length| length > settings.max_response_bytes as u64)
        {
            return Err(WebError::new(WebErrorCode::ResponseTooLarge));
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        let mut body = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(http::request_error)?;
            if chunk.len() > settings.max_response_bytes.saturating_sub(body.len()) {
                return Err(WebError::new(WebErrorCode::ResponseTooLarge));
            }
            body.extend_from_slice(&chunk);
        }

        let raw = String::from_utf8_lossy(&body);
        let (title, content) = if content_type.contains("text/plain")
            || content_type.contains("text/markdown")
            || content_type.contains("application/json")
        {
            (String::new(), normalize_whitespace(&raw))
        } else {
            extract_html_document(&raw)
        };
        if content.trim().is_empty() {
            return Err(WebError::new(WebErrorCode::InvalidResponse));
        }
        return Ok(WebResult {
            title,
            url: url.into(),
            content,
        });
    }
    Err(WebError::new(WebErrorCode::Redirect))
}

/// 根据联网出网代理设置配置内置浏览器请求。
fn apply_browser_proxy(
    request: &mut BrowserRequest,
    settings: &WebSettings,
) -> Result<(), WebError> {
    match settings.proxy_mode {
        WebProxyMode::Direct => {
            request.proxy = None;
            request.allow_private_network = false;
        }
        WebProxyMode::System => {
            // Obscura 底层 reqwest 会自动继承系统代理与代理环境变量；
            // 但其内置 SsrfGuardResolver 会拦截本机代理（127.0.0.1 / localhost）及 Clash Fake-IP（198.18.0.0/15），
            // 因此在入口与最终 URL 已通过 public_url 校验的前提下放开私网 DNS 限制。
            request.proxy = None;
            request.allow_private_network = true;
        }
        WebProxyMode::Custom => {
            let raw = settings.proxy_url.trim();
            if raw.is_empty() {
                return Err(WebError::new(WebErrorCode::InvalidSettings));
            }
            let parsed =
                Url::parse(raw).map_err(|_| WebError::new(WebErrorCode::InvalidSettings))?;
            if !matches!(parsed.scheme(), "http" | "https" | "socks5" | "socks5h")
                || parsed.host_str().is_none()
            {
                return Err(WebError::new(WebErrorCode::InvalidSettings));
            }
            request.proxy = Some(raw.to_owned());
            request.allow_private_network = true;
        }
    }
    Ok(())
}

/// 通过进程内 Obscura 无头浏览器（V8）渲染动态页面并提取标题与正文。
pub(super) async fn fetch_with_browser(
    scope: &Arc<PluginTaskScope>,
    target: &Url,
    settings: &WebSettings,
) -> Result<WebResult, WebError> {
    if !nuono_plugin::browser::is_available() {
        return Err(WebError::with_message(
            WebErrorCode::Disabled,
            "当前构建未启用内置 Obscura 浏览器引擎，请在 nuono.toml 的 [build] 中设置 obscura = true 并重新构建",
        ));
    }
    let target = http::public_url(target.as_str())?;
    let browser = PluginBrowser::for_scope(scope.clone());
    let mut request = BrowserRequest::new(target.as_str());
    request.wait_until = BrowserWaitUntil::Load;
    request.timeout = Duration::from_secs(settings.timeout_secs.clamp(1, 120));
    request.settle = Duration::from_millis(600);
    request.content = BrowserContent::Text;
    request.user_agent = Some(BROWSER_UA.to_owned());
    apply_browser_proxy(&mut request, settings)?;
    request.max_output_bytes = settings
        .max_response_bytes
        .clamp(64 * 1024, 4 * 1024 * 1024);

    let page = browser.fetch(request).await.map_err(|error| {
        let detail = error.to_string();
        if detail.contains("超时") || detail.contains("timed out") {
            WebError::new(WebErrorCode::Timeout)
        } else {
            WebError::new(WebErrorCode::Network)
        }
    })?;
    let content = normalize_whitespace(&page.content);
    if content.is_empty() {
        return Err(WebError::new(WebErrorCode::InvalidResponse));
    }
    let final_url: String = if page.url.trim().is_empty() {
        target.into()
    } else {
        http::public_url(&page.url)?.into()
    };
    Ok(WebResult {
        title: normalize_whitespace(&page.title),
        url: final_url,
        content,
    })
}

/// 从 HTML 源码提取 `<title>` 与去噪后的纯文本正文。
pub(super) fn extract_html_document(html: &str) -> (String, String) {
    let title = extract_title(html);
    let cleaned = strip_ignored_blocks(html);
    let mut text = String::with_capacity(cleaned.len().min(65_536));
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'<' {
            let start = i + 1;
            let mut end = start;
            while end < len && bytes[end] != b'>' {
                end += 1;
            }
            if end < len {
                let tag = cleaned[start..end].trim();
                let tag_name = tag
                    .trim_start_matches('/')
                    .split(|c: char| c.is_ascii_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    tag_name.as_str(),
                    "p" | "div"
                        | "br"
                        | "li"
                        | "tr"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "section"
                        | "article"
                        | "blockquote"
                        | "pre"
                        | "hr"
                ) {
                    text.push('\n');
                }
                i = end + 1;
                continue;
            }
        }
        let ch = cleaned[i..].chars().next().unwrap_or(' ');
        text.push(ch);
        i += ch.len_utf8();
    }

    let decoded = decode_html_entities(&text);
    (title, normalize_whitespace(&decoded))
}

/// 解析 DuckDuckGo 轻量 HTML 页面 (`https://html.duckduckgo.com/html/`) 返回的搜索结果。
pub(super) fn parse_duckduckgo_html(html: &str) -> Result<Vec<WebResult>, WebError> {
    let mut results = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = html[cursor..].find("result__a") {
        let class_pos = cursor + rel;
        let Some(tag_start) = html[..class_pos].rfind("<a") else {
            cursor = class_pos + 9;
            continue;
        };
        let Some(tag_end_rel) = html[tag_start..].find('>') else {
            break;
        };
        let open_tag = &html[tag_start..tag_start + tag_end_rel + 1];
        let after_open = tag_start + tag_end_rel + 1;
        let Some(close_rel) = html[after_open..].find("</a>") else {
            break;
        };
        let raw_title = &html[after_open..after_open + close_rel];
        let next_pos = after_open + close_rel + 4;

        let raw_href = extract_attr(open_tag, "href").unwrap_or_default();
        let resolved_url = unwrap_duckduckgo_url(&decode_html_entities(&raw_href));

        // 限制摘要查找窗口在下一条结果之前，避免跨条串位。
        let window_end = html[next_pos..]
            .find("result__a")
            .map(|offset| next_pos + offset)
            .unwrap_or(html.len());
        let window = &html[next_pos..window_end];
        let snippet = extract_class_inner_text(window, "result__snippet").unwrap_or_default();

        let title = normalize_whitespace(&decode_html_entities(&strip_tags(raw_title)));
        if let Some(url) = resolved_url
            && !title.is_empty()
        {
            results.push(WebResult {
                title,
                url,
                content: snippet,
            });
        }
        cursor = next_pos;
    }

    if results.is_empty() && looks_like_duckduckgo_challenge(html) {
        return Err(WebError::new(WebErrorCode::RateLimited));
    }

    Ok(results)
}

/// 识别 DuckDuckGo HTML 端返回的反爬/人机验证页，避免误判为“成功但 0 条结果”导致模型死循环空搜。
fn looks_like_duckduckgo_challenge(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    [
        "anomaly.js",
        "challenge-form",
        "bots use duckduckgo",
        "unfortunately, bots",
        "cc=botnet",
        "g-recaptcha",
        "select all squares",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn unwrap_duckduckgo_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if trimmed.starts_with('/') {
        format!("https://duckduckgo.com{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let parsed = Url::parse(&normalized).ok()?;
    if parsed
        .host_str()
        .is_some_and(|host| host.ends_with("duckduckgo.com"))
        && let Some((_, target)) = parsed.query_pairs().find(|(k, _)| k == "uddg")
    {
        return Some(target.into_owned());
    }
    Some(normalized)
}

fn extract_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let pos = lower.find(&needle)?;
    let rest = tag[pos + needle.len()..].trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find('"')?;
        return Some(quoted[..end].to_owned());
    }
    if let Some(quoted) = rest.strip_prefix('\'') {
        let end = quoted.find('\'')?;
        return Some(quoted[..end].to_owned());
    }
    let end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '>')
        .unwrap_or(rest.len());
    Some(rest[..end].to_owned())
}

fn extract_class_inner_text(fragment: &str, class_name: &str) -> Option<String> {
    let pos = fragment.find(class_name)?;
    let open_end = fragment[pos..].find('>')? + pos + 1;
    let close = fragment[open_end..]
        .find("</a>")
        .or_else(|| fragment[open_end..].find("</div>"))
        .or_else(|| fragment[open_end..].find("</span>"))?;
    let inner = &fragment[open_end..open_end + close];
    Some(normalize_whitespace(&decode_html_entities(&strip_tags(
        inner,
    ))))
}

fn extract_title(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(start) = lower.find("<title") else {
        return String::new();
    };
    let Some(open_end) = html[start..].find('>') else {
        return String::new();
    };
    let content_start = start + open_end + 1;
    let Some(close) = lower[content_start..].find("</title>") else {
        return String::new();
    };
    normalize_whitespace(&decode_html_entities(&strip_tags(
        &html[content_start..content_start + close],
    )))
}

fn strip_ignored_blocks(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let mut i = 0usize;
    let len = html.len();

    while i < len {
        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i += 4 + end + 3;
                continue;
            }
            break;
        }
        let mut skipped = false;
        for tag in ["script", "style", "noscript", "svg", "template", "iframe"] {
            let prefix = format!("<{tag}");
            if lower[i..].starts_with(&prefix) {
                let next = lower.as_bytes().get(i + prefix.len()).copied();
                if matches!(next, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
                    let close = format!("</{tag}>");
                    if let Some(end) = lower[i..].find(&close) {
                        i += end + close.len();
                    } else {
                        i = len;
                    }
                    skipped = true;
                    break;
                }
            }
        }
        if skipped {
            continue;
        }
        let ch = html[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';')
            && semi <= 12
        {
            let entity = &after[..semi];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".into()),
        "lt" => Some("<".into()),
        "gt" => Some(">".into()),
        "quot" => Some("\"".into()),
        "apos" | "#39" => Some("'".into()),
        "nbsp" => Some(" ".into()),
        "mdash" => Some("—".into()),
        "ndash" => Some("–".into()),
        "hellip" => Some("…".into()),
        other => {
            if let Some(hex) = other
                .strip_prefix("#x")
                .or_else(|| other.strip_prefix("#X"))
            {
                let code = u32::from_str_radix(hex, 16).ok()?;
                return char::from_u32(code).map(|c| c.to_string());
            }
            if let Some(dec) = other.strip_prefix('#') {
                let code = dec.parse::<u32>().ok()?;
                return char::from_u32(code).map(|c| c.to_string());
            }
            None
        }
    }
}

pub(super) fn normalize_whitespace(input: &str) -> String {
    let mut lines = Vec::new();
    let mut last_blank = true;
    for raw_line in input.lines() {
        let collapsed: String = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if !last_blank {
                lines.push(String::new());
                last_blank = true;
            }
        } else {
            lines.push(collapsed);
            last_blank = false;
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_html_document_strips_scripts_decodes_entities_and_keeps_paragraphs() {
        let html = r#"<!doctype html>
        <html>
          <head>
            <title>Nuono &amp; Rust &#8212; 文档</title>
            <style>body { color: red; }</style>
          </head>
          <body>
            <!-- comment -->
            <script>const secret = "ignored";</script>
            <h1>标题一</h1>
            <p>第一段内容 &lt;安全&gt;&nbsp;测试。</p>
            <p>第二段内容。</p>
          </body>
        </html>"#;
        let (title, content) = extract_html_document(html);
        assert_eq!(title, "Nuono & Rust — 文档");
        assert!(content.contains("标题一"));
        assert!(content.contains("第一段内容 <安全> 测试。"));
        assert!(content.contains("第二段内容。"));
        assert!(!content.contains("ignored"));
        assert!(!content.contains("color: red"));
    }

    #[test]
    fn parse_duckduckgo_html_unwraps_redirect_urls_and_snippets() {
        let html = r#"
        <div class="result">
          <a rel="nofollow" class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fwww.rust-lang.org%2F&amp;rut=123">Rust Programming Language</a>
          <a class="result__snippet">A language empowering everyone to build reliable software.</a>
        </div>
        <div class="result">
          <a class="result__a" href="https://example.com/guide">Example &amp; Guide</a>
          <div class="result__snippet">Second snippet text.</div>
        </div>
        "#;
        let items = parse_duckduckgo_html(html).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Rust Programming Language");
        assert_eq!(items[0].url, "https://www.rust-lang.org/");
        assert!(items[0].content.contains("reliable software"));
        assert_eq!(items[1].title, "Example & Guide");
        assert_eq!(items[1].url, "https://example.com/guide");
        assert_eq!(items[1].content, "Second snippet text.");

        let challenge = r#"<html><body><form id="challenge-form">Unfortunately, bots use DuckDuckGo too.</form><script src="/anomaly.js"></script></body></html>"#;
        let err = parse_duckduckgo_html(challenge).unwrap_err();
        assert_eq!(err.code, WebErrorCode::RateLimited);
    }

    #[test]
    fn apply_browser_proxy_respects_direct_system_and_custom_modes() {
        let base = WebSettings::default();

        let mut req = BrowserRequest::new("https://example.com");
        let direct = WebSettings {
            proxy_mode: WebProxyMode::Direct,
            ..base.clone()
        };
        apply_browser_proxy(&mut req, &direct).unwrap();
        assert!(req.proxy.is_none());
        assert!(!req.allow_private_network);

        let mut req = BrowserRequest::new("https://example.com");
        let system = WebSettings {
            proxy_mode: WebProxyMode::System,
            ..base.clone()
        };
        apply_browser_proxy(&mut req, &system).unwrap();
        assert!(req.proxy.is_none());
        assert!(req.allow_private_network);

        let mut req = BrowserRequest::new("https://example.com");
        let custom = WebSettings {
            proxy_mode: WebProxyMode::Custom,
            proxy_url: "http://127.0.0.1:7890".into(),
            ..base.clone()
        };
        apply_browser_proxy(&mut req, &custom).unwrap();
        assert_eq!(req.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(req.allow_private_network);

        let mut req = BrowserRequest::new("https://example.com");
        let empty = WebSettings {
            proxy_mode: WebProxyMode::Custom,
            proxy_url: "   ".into(),
            ..base.clone()
        };
        assert_eq!(
            apply_browser_proxy(&mut req, &empty).unwrap_err().code,
            WebErrorCode::InvalidSettings
        );

        let mut req = BrowserRequest::new("https://example.com");
        let bad_scheme = WebSettings {
            proxy_mode: WebProxyMode::Custom,
            proxy_url: "ftp://127.0.0.1:7890".into(),
            ..base
        };
        assert_eq!(
            apply_browser_proxy(&mut req, &bad_scheme).unwrap_err().code,
            WebErrorCode::InvalidSettings
        );
    }
}
