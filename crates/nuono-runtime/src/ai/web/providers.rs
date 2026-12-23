//! 官方联网搜索与网页抓取服务商协议适配层。
//!
//! 已接入服务商：
//! - Tavily (`api.tavily.com`)：搜索 + 正文提取
//! - Exa (`api.exa.ai`)：搜索 + 正文提取
//! - Firecrawl (`api.firecrawl.dev`)：搜索 + 正文抓取
//! - Jina (`s.jina.ai` / `r.jina.ai`)：搜索 + 正文读取
//! - 博查 Bocha (`api.bochaai.com`)：中文网页搜索
//! - Brave Search (`api.search.brave.com`)：网页搜索
//! - Serper (`google.serper.dev`)：Google 网页搜索
//! - SearXNG（管理员自建实例）：多引擎聚合搜索
//! - DuckDuckGo (`html.duckduckgo.com`)：免密钥轻量搜索

use super::{WebError, WebErrorCode, WebProvider, WebResult, WebSettings, WebSource, local_fetch};
use reqwest::{
    Method,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, USER_AGENT},
};
use serde_json::{Value, json};
use url::Url;

const DUCKDUCKGO_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResponseFormat {
    Json,
    Html,
}

pub(super) struct ProviderRequest {
    pub url: Url,
    pub method: Method,
    pub headers: HeaderMap,
    pub body: Option<Value>,
    pub response_format: ResponseFormat,
    /// 仅对管理员显式配置的自建 SearXNG 实例放开固定域名白名单校验。
    pub allow_custom_host: bool,
}

fn require_key(source: &WebSource) -> Result<&str, WebError> {
    source
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| WebError::new(WebErrorCode::NoSource))
}

fn auth_header_value(raw: &str) -> Result<HeaderValue, WebError> {
    let mut value =
        HeaderValue::from_str(raw).map_err(|_| WebError::new(WebErrorCode::InvalidSettings))?;
    value.set_sensitive(true);
    Ok(value)
}

fn request(
    source: &WebSource,
    endpoint: &str,
    method: Method,
    body: Option<Value>,
) -> Result<ProviderRequest, WebError> {
    let key = require_key(source)?;
    let mut headers = HeaderMap::new();
    match source.provider {
        WebProvider::Exa => {
            headers.insert("x-api-key", auth_header_value(key)?);
        }
        WebProvider::Brave => {
            headers.insert("X-Subscription-Token", auth_header_value(key)?);
        }
        WebProvider::Serper => {
            headers.insert("X-API-KEY", auth_header_value(key)?);
        }
        _ => {
            headers.insert(AUTHORIZATION, auth_header_value(&format!("Bearer {key}"))?);
        }
    }
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    if body.is_some() {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    Ok(ProviderRequest {
        url: Url::parse(endpoint).map_err(|_| WebError::new(WebErrorCode::InvalidSettings))?,
        method,
        headers,
        body,
        response_format: ResponseFormat::Json,
        allow_custom_host: false,
    })
}

fn optional_bearer_request(
    source: &WebSource,
    endpoint: &str,
    method: Method,
    body: Option<Value>,
) -> Result<ProviderRequest, WebError> {
    let mut headers = HeaderMap::new();
    if let Some(key) = source
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        headers.insert(AUTHORIZATION, auth_header_value(&format!("Bearer {key}"))?);
    }
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    if body.is_some() {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    Ok(ProviderRequest {
        url: Url::parse(endpoint).map_err(|_| WebError::new(WebErrorCode::InvalidSettings))?,
        method,
        headers,
        body,
        response_format: ResponseFormat::Json,
        allow_custom_host: false,
    })
}

pub(super) fn search_request(
    source: &WebSource,
    query: &str,
    limit: usize,
    settings: &WebSettings,
) -> Result<ProviderRequest, WebError> {
    match source.provider {
        WebProvider::Tavily => request(
            source,
            "https://api.tavily.com/search",
            Method::POST,
            Some(
                json!({"query":query,"max_results":limit,"search_depth":settings.search_depth,
                "include_answer":false,"include_raw_content":false,"include_images":false,"auto_parameters":false}),
            ),
        ),
        WebProvider::Exa => request(
            source,
            "https://api.exa.ai/search",
            Method::POST,
            Some(json!({"query":query,"numResults":limit,"contents":{"text":true}})),
        ),
        WebProvider::Firecrawl => {
            if query.chars().count() > 500 {
                return Err(WebError::new(WebErrorCode::InvalidInput));
            }
            request(
                source,
                "https://api.firecrawl.dev/v2/search",
                Method::POST,
                Some(
                    json!({"query":query,"limit":limit,"sources":["web"],"timeout":settings.timeout_secs * 1000}),
                ),
            )
        }
        WebProvider::Jina => {
            let mut wire = request(source, "https://s.jina.ai/", Method::GET, None)?;
            wire.url
                .path_segments_mut()
                .map_err(|_| WebError::new(WebErrorCode::InvalidSettings))?
                .push(query);
            wire.headers
                .insert("x-respond-with", HeaderValue::from_static("markdown"));
            Ok(wire)
        }
        WebProvider::Deepseek => request(
            source,
            "https://api.deepseek.com/v1/tools/search",
            Method::POST,
            Some(json!({
                "query": query,
                "count": limit,
                "need_content": false,
            })),
        ),
        WebProvider::Anysearch => optional_bearer_request(
            source,
            "https://api.anysearch.com/v1/search",
            Method::POST,
            Some(json!({
                "query": query,
                "max_results": limit,
            })),
        ),
        WebProvider::Bocha => request(
            source,
            "https://api.bochaai.com/v1/web-search",
            Method::POST,
            Some(json!({
                "query": query,
                "count": limit,
                "summary": true,
            })),
        ),
        WebProvider::Brave => {
            let mut wire = request(
                source,
                "https://api.search.brave.com/res/v1/web/search",
                Method::GET,
                None,
            )?;
            wire.url
                .query_pairs_mut()
                .append_pair("q", query)
                .append_pair("count", &limit.to_string());
            Ok(wire)
        }
        WebProvider::Serper => request(
            source,
            "https://google.serper.dev/search",
            Method::POST,
            Some(json!({
                "q": query,
                "num": limit,
            })),
        ),
        WebProvider::Searxng => {
            let base = settings.searxng_url.trim().trim_end_matches('/');
            if base.is_empty() {
                return Err(WebError::new(WebErrorCode::InvalidSettings));
            }
            let endpoint = if base.ends_with("/search") {
                base.to_owned()
            } else {
                format!("{base}/search")
            };
            let mut url =
                Url::parse(&endpoint).map_err(|_| WebError::new(WebErrorCode::InvalidSettings))?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(WebError::new(WebErrorCode::InvalidSettings));
            }
            url.query_pairs_mut()
                .append_pair("q", query)
                .append_pair("format", "json");
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
            Ok(ProviderRequest {
                url,
                method: Method::GET,
                headers,
                body: None,
                response_format: ResponseFormat::Json,
                allow_custom_host: true,
            })
        }
        WebProvider::Duckduckgo => {
            let mut url = Url::parse("https://html.duckduckgo.com/html/")
                .map_err(|_| WebError::new(WebErrorCode::InvalidSettings))?;
            url.query_pairs_mut().append_pair("q", query);
            let mut headers = HeaderMap::new();
            headers.insert(ACCEPT, HeaderValue::from_static("text/html"));
            headers.insert(USER_AGENT, HeaderValue::from_static(DUCKDUCKGO_UA));
            Ok(ProviderRequest {
                url,
                method: Method::GET,
                headers,
                body: None,
                response_format: ResponseFormat::Html,
                allow_custom_host: false,
            })
        }
        WebProvider::Local | WebProvider::Browser => {
            Err(WebError::new(WebErrorCode::InvalidSettings))
        }
    }
}

pub(super) fn fetch_request(
    source: &WebSource,
    url: &Url,
    settings: &WebSettings,
) -> Result<ProviderRequest, WebError> {
    match source.provider {
        WebProvider::Tavily => request(
            source,
            "https://api.tavily.com/extract",
            Method::POST,
            Some(
                json!({"urls":[url.as_str()],"extract_depth":"basic","format":"markdown","include_images":false}),
            ),
        ),
        WebProvider::Exa => request(
            source,
            "https://api.exa.ai/contents",
            Method::POST,
            Some(json!({"urls":[url.as_str()],"text":true})),
        ),
        WebProvider::Firecrawl => request(
            source,
            "https://api.firecrawl.dev/v2/scrape",
            Method::POST,
            Some(
                json!({"url":url.as_str(),"formats":["markdown"],"onlyMainContent":true,"timeout":settings.timeout_secs * 1000}),
            ),
        ),
        WebProvider::Jina => request(
            source,
            "https://r.jina.ai/",
            Method::POST,
            Some(json!({"url":url.as_str()})),
        ),
        WebProvider::Deepseek => request(
            source,
            "https://api.deepseek.com/v1/tools/fetch",
            Method::POST,
            Some(json!({"url": url.as_str()})),
        ),
        WebProvider::Anysearch => optional_bearer_request(
            source,
            "https://api.anysearch.com/v1/extract",
            Method::POST,
            Some(json!({"url": url.as_str()})),
        ),
        _ => Err(WebError::new(WebErrorCode::InvalidSettings)),
    }
}

fn first_string(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| {
            value
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
        })
        .unwrap_or_default()
        .to_owned()
}

fn exa_text(value: &Value) -> String {
    let text = first_string(value, &["text", "summary"]);
    if !text.is_empty() {
        return text;
    }
    value
        .get("highlights")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn brave_text(value: &Value) -> String {
    let mut parts = Vec::new();
    let desc = first_string(value, &["description"]);
    if !desc.is_empty() {
        parts.push(desc);
    }
    if let Some(extra) = value.get("extra_snippets").and_then(Value::as_array) {
        for item in extra.iter().filter_map(Value::as_str) {
            if !item.trim().is_empty() {
                parts.push(item.to_owned());
            }
        }
    }
    parts.join("\n")
}

fn array_at<'a>(value: &'a Value, path: &str) -> Result<&'a [Value], WebError> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| WebError::new(WebErrorCode::InvalidResponse))
}

pub(super) fn search_results(
    provider: WebProvider,
    value: &Value,
) -> Result<Vec<WebResult>, WebError> {
    if provider == WebProvider::Duckduckgo {
        let html = value
            .as_str()
            .ok_or_else(|| WebError::new(WebErrorCode::InvalidResponse))?;
        return local_fetch::parse_duckduckgo_html(html);
    }
    let rows = match provider {
        WebProvider::Tavily | WebProvider::Exa | WebProvider::Deepseek | WebProvider::Searxng => {
            array_at(value, "/results")?
        }
        WebProvider::Anysearch => {
            if value
                .get("code")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
            {
                return Err(WebError::new(WebErrorCode::InvalidResponse));
            }
            array_at(value, "/data/results").or_else(|_| array_at(value, "/results"))?
        }
        WebProvider::Firecrawl => {
            if value.get("success").and_then(Value::as_bool) == Some(false) {
                return Err(WebError::new(WebErrorCode::InvalidResponse));
            }
            array_at(value, "/data/web")?
        }
        WebProvider::Jina => {
            if value
                .get("code")
                .and_then(Value::as_u64)
                .is_some_and(|code| code != 200)
            {
                return Err(WebError::new(WebErrorCode::InvalidResponse));
            }
            array_at(value, "/data")?
        }
        WebProvider::Bocha => {
            if value
                .get("code")
                .and_then(Value::as_u64)
                .is_some_and(|code| code != 200)
            {
                return Err(WebError::new(WebErrorCode::InvalidResponse));
            }
            array_at(value, "/data/webPages/value")?
        }
        WebProvider::Brave => array_at(value, "/web/results")?,
        WebProvider::Serper => array_at(value, "/organic")?,
        WebProvider::Duckduckgo | WebProvider::Local | WebProvider::Browser => {
            return Err(WebError::new(WebErrorCode::InvalidSettings));
        }
    };
    rows.iter()
        .map(|row| {
            let url = match provider {
                WebProvider::Serper => row.get("link").and_then(Value::as_str),
                _ => row.get("url").and_then(Value::as_str),
            }
            .ok_or_else(|| WebError::new(WebErrorCode::InvalidResponse))?;
            let title = match provider {
                WebProvider::Bocha => first_string(row, &["name", "title"]),
                _ => first_string(row, &["title", "name"]),
            };
            let content = match provider {
                WebProvider::Tavily => first_string(row, &["content", "raw_content"]),
                WebProvider::Exa => exa_text(row),
                WebProvider::Firecrawl => {
                    first_string(row, &["description", "markdown", "snippet"])
                }
                WebProvider::Jina => first_string(row, &["content", "description"]),
                WebProvider::Deepseek => first_string(row, &["summary", "snippet", "content"]),
                WebProvider::Anysearch => first_string(row, &["snippet", "content", "description"]),
                WebProvider::Bocha => first_string(row, &["summary", "snippet"]),
                WebProvider::Brave => brave_text(row),
                WebProvider::Serper => first_string(row, &["snippet", "description"]),
                WebProvider::Searxng => first_string(row, &["content", "snippet", "description"]),
                WebProvider::Duckduckgo | WebProvider::Local | WebProvider::Browser => {
                    String::new()
                }
            };
            Ok(WebResult {
                title,
                url: url.into(),
                content,
            })
        })
        .collect()
}

pub(super) fn fetch_result(
    provider: WebProvider,
    value: &Value,
    requested: &Url,
) -> Result<WebResult, WebError> {
    let row = match provider {
        WebProvider::Tavily | WebProvider::Exa => array_at(value, "/results")?
            .first()
            .ok_or_else(|| WebError::new(WebErrorCode::InvalidResponse))?,
        WebProvider::Firecrawl => {
            if value.get("success").and_then(Value::as_bool) == Some(false) {
                return Err(WebError::new(WebErrorCode::InvalidResponse));
            }
            value
                .get("data")
                .filter(|data| data.is_object())
                .ok_or_else(|| WebError::new(WebErrorCode::InvalidResponse))?
        }
        WebProvider::Jina => {
            if value
                .get("code")
                .and_then(Value::as_u64)
                .is_some_and(|code| code != 200)
            {
                return Err(WebError::new(WebErrorCode::InvalidResponse));
            }
            value
                .get("data")
                .filter(|data| data.is_object())
                .ok_or_else(|| WebError::new(WebErrorCode::InvalidResponse))?
        }
        WebProvider::Deepseek => value
            .as_object()
            .map(|_| value)
            .ok_or_else(|| WebError::new(WebErrorCode::InvalidResponse))?,
        WebProvider::Anysearch => {
            if value
                .get("code")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0)
            {
                return Err(WebError::new(WebErrorCode::InvalidResponse));
            }
            value
                .get("data")
                .filter(|data| data.is_object())
                .ok_or_else(|| WebError::new(WebErrorCode::InvalidResponse))?
        }
        _ => return Err(WebError::new(WebErrorCode::InvalidSettings)),
    };
    let content = match provider {
        WebProvider::Tavily => first_string(row, &["raw_content", "content"]),
        WebProvider::Exa => exa_text(row),
        WebProvider::Firecrawl => first_string(row, &["markdown"]),
        WebProvider::Jina | WebProvider::Deepseek | WebProvider::Anysearch => {
            first_string(row, &["content", "markdown"])
        }
        _ => String::new(),
    };
    let (title, url) = if provider == WebProvider::Firecrawl {
        let metadata = &row["metadata"];
        (
            first_string(metadata, &["title"]),
            first_string(metadata, &["sourceURL", "url"]),
        )
    } else {
        (first_string(row, &["title"]), first_string(row, &["url"]))
    };
    if content.trim().is_empty() {
        return Err(WebError::new(WebErrorCode::InvalidResponse));
    }
    Ok(WebResult {
        title,
        url: if url.is_empty() {
            requested.as_str().into()
        } else {
            url
        },
        content,
    })
}
