use crate::model::{self, Post};
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub const BEARER: &str = "AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";

#[derive(Default)]
pub struct Sync {
    pub running: bool,
    pub pages: usize,
    pub posts: usize,
    pub error: String,
    pub done: bool,
    pub msg: String,
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub base: String,
    pub path: String,
    pub variables: String,
    pub features: String,
    pub auth_token: String,
    pub ct0: String,
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// 从任意粘贴内容里找 cookie（兼容 "Cookie: xxx"、curl -H 'cookie: ...'、纯 cookie 串）
fn pick_cookie(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let idx = lower.find("cookie:")?;
    let rest = &text[idx + 7..];
    let end = rest
        .find(|c| c == '\'' || c == '"' || c == '\n' || c == '\r')
        .unwrap_or(rest.len());
    Some(rest[..end].trim().to_string())
}

fn cookie_val(cookie: &str, name: &str) -> Option<String> {
    for part in cookie.split(';') {
        let p = part.trim();
        if let Some(v) = p.strip_prefix(&format!("{name}=")) {
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split('?').nth(1)?;
    for pair in q.split('&') {
        let mut it = pair.splitn(2, '=');
        if it.next()? == key {
            return Some(pct_decode(it.next().unwrap_or("")));
        }
    }
    None
}

/// 解析粘贴内容：支持 Copy as cURL（推荐）或只有 Cookie 的情况
pub fn parse_input(text: &str, cached: Option<&Spec>) -> Result<Spec, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("先粘贴 Copy as cURL 的内容，或者只粘贴 Cookie 串".into());
    }
    let cookie = pick_cookie(text)
        .or_else(|| {
            if text.contains("auth_token=") || text.contains("ct0=") {
                Some(text.to_string())
            } else {
                None
            }
        })
        .ok_or("没找到 Cookie，确认复制的是请求头里的 Cookie 或 Copy as cURL 的整段内容")?;

    let auth_token = cookie_val(&cookie, "auth_token")
        .ok_or("Cookie 里缺少 auth_token（它可能藏在 Copy as cURL 的 -H 'cookie:' 里）")?;
    let ct0 = cookie_val(&cookie, "ct0").ok_or("Cookie 里缺少 ct0")?;

    // 优先用粘贴内容里的 GraphQL 请求（含 queryId / variables / features）
    if let Some(pos) = text.find("/i/api/graphql/") {
        let tail = &text[pos..];
        let end = tail
            .find(|c| c == '\'' || c == '"' || c == ' ' || c == '\n' || c == '\r')
            .unwrap_or(tail.len());
        let urlpath = &tail[..end];
        if let (Some(vars), Some(feats)) = (query_param(urlpath, "variables"), query_param(urlpath, "features")) {
            let path = urlpath.split('?').next().unwrap_or(urlpath).to_string();
            // 复制错请求（比如 Bookmarks）时直接说清楚，别抓回一堆不相干的数据
            if !path.rsplit('/').next().unwrap_or("").starts_with("Likes") {
                return Err("这段 cURL 不是点赞列表（Likes）的请求，请在 Network 里找 `graphql/…/Likes` 那一条".into());
            }
            return Ok(Spec {
                base: "https://x.com".into(),
                path,
                variables: vars,
                features: feats,
                auth_token,
                ct0,
            });
        }
    }

    // 只有 Cookie：沿用上次成功的 queryId / features
    if let Some(c) = cached {
        if !c.features.is_empty() {
            let v: Value = serde_json::from_str(&c.variables).unwrap_or(Value::Null);
            let uid = v.get("userId").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if uid.is_empty() {
                return Err("只有 Cookie 时还需要账号 ID：请改用 Copy as cURL 的方式粘贴一次".into());
            }
            return Ok(Spec {
                base: "https://x.com".into(),
                path: c.path.clone(),
                variables: c.variables.clone(),
                features: c.features.clone(),
                auth_token,
                ct0,
            });
        }
    }
    Err("只给了 Cookie，但缺少 queryId/features。请在 Network 里右键 Likes 请求 → Copy as cURL，再粘一次".into())
}

fn find_cursor(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            if m.get("cursorType").and_then(|x| x.as_str()) == Some("Bottom") {
                if let Some(s) = m.get("value").and_then(|x| x.as_str()) {
                    out.push(s.to_string());
                }
            }
            for (_, val) in m {
                find_cursor(val, out);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| find_cursor(x, out)),
        _ => {}
    }
}

fn set_vars(raw: &str, cursor: Option<&str>) -> String {
    let mut v: Value = serde_json::from_str(raw).unwrap_or(Value::Object(Default::default()));
    if let Value::Object(ref mut m) = v {
        m.remove("cursor");
        if let Some(c) = cursor {
            m.insert("cursor".into(), Value::String(c.into()));
        }
    }
    v.to_string()
}

/// 单页请求最多尝试几次（限流 / 5xx / 网络错误）
const MAX_ATTEMPTS: u32 = 3;

/// X 在 429 时用 `x-rate-limit-reset`（Unix 秒）告诉我们什么时候恢复；换算成等待秒数，夹在 2~60 之间。
fn retry_after(headers: &reqwest::header::HeaderMap) -> u64 {
    let reset = headers
        .get("x-rate-limit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i64>().ok());
    let now = chrono::Utc::now().timestamp();
    reset
        .map(|t| (t - now).clamp(2, 60) as u64)
        .unwrap_or(15)
}

/// 请求一页，失败按类型退避重试。返回解析好的 JSON。
async fn fetch_page(
    client: &reqwest::Client,
    spec: &Spec,
    url: &str,
    state: &Arc<Mutex<Sync>>,
) -> Result<Value, String> {
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let sent = client
            .get(url)
            .timeout(std::time::Duration::from_secs(45))
            .header("authorization", format!("Bearer {}", BEARER))
            .header("x-csrf-token", &spec.ct0)
            .header("x-twitter-auth-type", "OAuth2Session")
            .header("x-twitter-active-user", "yes")
            .header("referer", "https://x.com/i/history/likes")
            .header(
                "cookie",
                format!("auth_token={}; ct0={}", spec.auth_token, spec.ct0),
            )
            .send()
            .await;
        let resp = match sent {
            Ok(r) => r,
            Err(e) => {
                if attempt < MAX_ATTEMPTS {
                    if let Ok(mut s) = state.lock() {
                        s.msg = format!("网络错误，第 {attempt} 次重试…");
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(attempt as u64)).await;
                    continue;
                }
                return Err(format!("请求失败：{}", crate::util::describe(&e)));
            }
        };

        let status = resp.status();
        if status.as_u16() == 429 || status.is_server_error() {
            let limited = status.as_u16() == 429;
            // 限流按服务端给的时间等；5xx 一般是抖动，短等即可
            let wait = if limited { retry_after(resp.headers()) } else { 2 };
            if attempt < MAX_ATTEMPTS {
                if let Ok(mut s) = state.lock() {
                    s.msg = format!(
                        "{}，{wait} 秒后重试（{attempt}/{})",
                        if limited { "被限流" } else { "服务端异常" },
                        MAX_ATTEMPTS - 1
                    );
                }
                tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
                continue;
            }
            return Err(format!(
                "HTTP {status}，重试 {} 次后仍失败，等几分钟再来",
                MAX_ATTEMPTS - 1
            ));
        }

        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let hint = match status.as_u16() {
                401 | 403 => "，令牌已失效或权限不足，重新复制一次",
                404 => "，queryId 已过期，请重新 Copy as cURL",
                _ => "",
            };
            return Err(format!(
                "HTTP {}{}：{}",
                status.as_u16(),
                hint,
                body.chars().take(200).collect::<String>()
            ));
        }
        return serde_json::from_str(&body).map_err(|e| format!("响应解析失败：{e}"));
    }
}

pub async fn fetch_all(
    client: &reqwest::Client,
    spec: &Spec,
    state: Arc<Mutex<Sync>>,
) -> Result<Vec<Post>, String> {
    let mut all: Vec<Post> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    while pages < 300 {
        let vars = set_vars(&spec.variables, cursor.as_deref());
        let url = format!(
            "{}{}?variables={}&features={}",
            spec.base,
            spec.path,
            pct_encode(&vars),
            pct_encode(&spec.features)
        );
        let json = fetch_page(client, spec, &url, &state).await?;
        let batch = model::parse_value(&json);
        let mut added = 0;
        for p in batch {
            if seen.insert(p.id.clone()) {
                all.push(p);
                added += 1;
            }
        }
        let mut cursors = Vec::new();
        find_cursor(&json, &mut cursors);
        pages += 1;
        if let Ok(mut s) = state.lock() {
            s.pages = pages;
            s.posts = all.len();
            s.msg = format!("已抓取 {pages} 页 / {} 条", all.len());
        }
        // 没有新帖子、没有下一页、或者游标不再前进（防止服务端返回同一个游标导致死循环）
        if added == 0 || cursors.is_empty() || Some(&cursors[0]) == cursor.as_ref() {
            break;
        }
        cursor = Some(cursors[0].clone());
    }
    if all.is_empty() {
        return Err("接口返回成功但没有解析到帖子".into());
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_curl() {
        let curl = r#"curl 'https://x.com/i/api/graphql/ABC123/Likes?variables=%7B%22userId%22%3A%22123%22%2C%22count%22%3A40%7D&features=%7B%22a%22%3Atrue%7D' \
  -H 'cookie: guest_id=1; auth_token=deadbeef; ct0=csrf123; twid=u%3D1' \
  -H 'authorization: Bearer xx'"#;
        let spec = parse_input(curl, None).expect("parse");
        assert_eq!(spec.path, "/i/api/graphql/ABC123/Likes");
        assert_eq!(spec.auth_token, "deadbeef");
        assert_eq!(spec.ct0, "csrf123");
        assert!(spec.variables.contains("\"userId\":\"123\""));
        assert_eq!(spec.features, r#"{"a":true}"#);
    }

    #[test]
    fn cookie_only_needs_cache() {
        let err = parse_input("auth_token=abc; ct0=def", None).unwrap_err();
        assert!(err.contains("queryId"));
        let cached = Spec {
            base: "https://x.com".into(),
            path: "/i/api/graphql/X/Likes".into(),
            variables: r#"{"userId":"42","count":20}"#.into(),
            features: r#"{"a":true}"#.into(),
            auth_token: String::new(),
            ct0: String::new(),
        };
        let spec = parse_input("auth_token=abc; ct0=def", Some(&cached)).expect("cache");
        assert_eq!(spec.auth_token, "abc");
        assert_eq!(spec.variables, r#"{"userId":"42","count":20}"#);
    }

    #[test]
    fn cursor_injection_keeps_type() {
        let out = set_vars(r#"{"userId":"1","count":40,"cursor":null}"#, Some("CUR"));
        assert!(out.contains("\"cursor\":\"CUR\""));
        let none = set_vars(r#"{"userId":"1","count":40,"cursor":"X"}"#, None);
        assert!(!none.contains("cursor"));
    }

    #[test]
    fn rejects_requests_that_are_not_likes() {
        let curl = "curl 'https://x.com/i/api/graphql/ABC/Bookmarks?variables=%7B%7D&features=%7B%7D' -H 'cookie: auth_token=a; ct0=b'";
        let err = parse_input(curl, None).unwrap_err();
        assert!(err.contains("不是点赞列表"), "{err}");
    }

    #[test]
    fn retry_wait_is_clamped() {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert("x-rate-limit-reset", chrono::Utc::now().timestamp().to_string().parse().unwrap());
        assert_eq!(retry_after(&h), 2, "已经过期也要等一小会儿");
        h.insert("x-rate-limit-reset", (chrono::Utc::now().timestamp() + 600).to_string().parse().unwrap());
        assert_eq!(retry_after(&h), 60, "再久也不超过一分钟");
        assert_eq!(retry_after(&reqwest::header::HeaderMap::new()), 15);
    }

    #[tokio::test]
    async fn gives_up_after_repeated_server_errors() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let spec = Spec {
            base: format!("http://{}", listener.local_addr().unwrap()),
            path: "/i/api/graphql/X/Likes".into(),
            variables: "{}".into(),
            features: "{}".into(),
            auth_token: "a".into(),
            ct0: "c".into(),
        };
        std::thread::spawn(move || {
            let mut served = 0;
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                served += 1;
                // 第一次 503（马上重试），之后一直 401（不重试）
                let status = if served == 1 { "503 Service Unavailable" } else { "401 Unauthorized" };
                let resp = format!("HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno");
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let state = Arc::new(Mutex::new(Sync::default()));
        let err = fetch_all(&reqwest::Client::new(), &spec, state.clone()).await.unwrap_err();
        assert!(err.starts_with("HTTP 401"), "{err}");
        assert!(err.contains("令牌已失效"), "{err}");
    }

    fn page(ids: &[&str], cursor: Option<&str>) -> String {
        let mut entries: Vec<String> = ids
            .iter()
            .map(|id| format!(
                r#"{{"content":{{"itemContent":{{"tweet_results":{{"result":{{"rest_id":"{id}","legacy":{{"full_text":"hello {id}","created_at":"Mon Nov 02 17:01:26 +0000 2026","favorite_count":5,"retweet_count":2,"reply_count":1,"extended_entities":{{"media":[]}}}},"core":{{"user_results":{{"result":{{"core":{{"screen_name":"user{id}","name":"User {id}"}}}}}}}}}}}}}}}}}}"#
            ))
            .collect();
        if let Some(c) = cursor {
            entries.push(format!(
                r#"{{"content":{{"entryType":"TimelineTimelineCursor","cursorType":"Bottom","value":"{c}"}}}}"#
            ));
        }
        format!(
            r#"{{"data":{{"user":{{"result":{{"timeline":{{"timeline":{{"instructions":[{{"type":"TimelineAddEntries","entries":[{}]}}]}}}}}}}}}}}}"#,
            entries.join(",")
        )
    }

    #[tokio::test]
    async fn paginates_against_mock_server() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut served = 0;
            for stream in listener.incoming() {
                let mut s = stream.unwrap();
                s.set_read_timeout(Some(std::time::Duration::from_secs(3))).ok();
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let body = if served == 0 {
                    page(&["111"], Some("CURSOR2"))
                } else {
                    page(&["222"], None)
                };
                served += 1;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
                if served >= 2 {
                    break;
                }
            }
        });

        let client = reqwest::Client::new();
        let spec = Spec {
            base: format!("http://{}", addr),
            path: "/i/api/graphql/X/Likes".into(),
            variables: r#"{"userId":"1","count":2}"#.into(),
            features: "{}".into(),
            auth_token: "a".into(),
            ct0: "c".into(),
        };
        let state = Arc::new(Mutex::new(Sync::default()));
        let posts = fetch_all(&client, &spec, state.clone()).await.expect("fetch");
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0].id, "111");
        assert_eq!(posts[1].id, "222");
        assert_eq!(posts[0].sn, "user111");
        let st = state.lock().unwrap();
        assert_eq!(st.pages, 2);
    }
}
