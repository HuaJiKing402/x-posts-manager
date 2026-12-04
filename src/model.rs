use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Media {
    pub kind: String,
    pub best: String,
    pub ext: String,
    pub w: u64,
    pub h: u64,
    pub bitrate: u64,
    /// 视频/动图的官方封面图（pbs 直链），照片为空
    #[serde(default)]
    pub thumb: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Post {
    pub id: String,
    pub sn: String,
    pub name: String,
    pub text: String,
    pub iso: String,
    pub date: String,
    pub fav: u64,
    pub rt: u64,
    pub reply: u64,
    pub views: u64,
    pub media: Vec<Media>,
    #[serde(default)]
    pub imported_at: String,
}

fn u64_of(v: &Value) -> u64 {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        .unwrap_or(0)
}

fn str_of<'a>(v: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut cur = v;
    for k in path {
        cur = cur.get(*k)?;
    }
    cur.as_str()
}

/// 从推文对象里取正文：优先 note_tweet（长推文），退回 legacy.full_text
fn text_of(t: &Value) -> String {
    if let Some(s) = str_of(
        t,
        &[
            "note_tweet",
            "note_tweet_results",
            "result",
            "text",
        ],
    ) {
        if !s.trim().is_empty() {
            return s.to_string();
        }
    }
    str_of(t, &["legacy", "full_text"])
        .unwrap_or("")
        .to_string()
}

fn user_of(t: &Value) -> (String, String) {
    let u = &t["core"]["user_results"]["result"];
    let sn = str_of(u, &["core", "screen_name"])
        .or_else(|| str_of(u, &["legacy", "screen_name"]))
        .unwrap_or("unknown")
        .to_string();
    let name = str_of(u, &["core", "name"])
        .or_else(|| str_of(u, &["legacy", "name"]))
        .unwrap_or(&sn)
        .to_string();
    (sn, name)
}

fn ext_of(url: &str) -> String {
    let path = url.split('?').next().unwrap_or(url);
    let ext = path.rsplit('.').next().unwrap_or("jpg").to_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "gif" => ext,
        _ => "jpg".to_string(),
    }
}

fn media_of(t: &Value) -> Vec<Media> {
    let arr = t["legacy"]["extended_entities"]["media"]
        .as_array()
        .or_else(|| t["legacy"]["entities"]["media"].as_array());
    let Some(arr) = arr else { return Vec::new() };
    let mut out = Vec::new();
    for m in arr {
        let kind = m["type"].as_str().unwrap_or("photo").to_string();
        let w = u64_of(&m["original_info"]["width"]);
        let h = u64_of(&m["original_info"]["height"]);
        if kind == "photo" {
            let raw = m["media_url_https"].as_str().unwrap_or("");
            if raw.is_empty() {
                continue;
            }
            let base = raw.split('?').next().unwrap_or(raw).to_string();
            out.push(Media {
                best: format!("{}?name=orig", base),
                ext: ext_of(raw),
                kind,
                w,
                h,
                bitrate: 0,
                thumb: String::new(),
            });
        } else {
            let vars = m["video_info"]["variants"].as_array().cloned().unwrap_or_default();
            let mut best: Option<(u64, String)> = None;
            for v in &vars {
                let ct = v["content_type"].as_str().unwrap_or("");
                let url = v["url"].as_str().unwrap_or("");
                if !ct.starts_with("video/mp4") || url.is_empty() {
                    continue;
                }
                let br = u64_of(&v["bitrate"]);
                if best.as_ref().map(|b| br > b.0).unwrap_or(true) {
                    best = Some((br, url.to_string()));
                }
            }
            let Some((br, url)) = best else { continue };
            let thumb = m["media_url_https"]
                .as_str()
                .map(|u| u.split('?').next().unwrap_or(u).to_string())
                .unwrap_or_default();
            out.push(Media {
                best: url,
                ext: "mp4".into(),
                kind,
                w,
                h,
                bitrate: br,
                thumb,
            });
        }
    }
    out
}

fn from_tweet(t: &Value) -> Option<Post> {
    let id = t["rest_id"].as_str()?.to_string();
    let (sn, name) = user_of(t);
    let raw_date = str_of(t, &["legacy", "created_at"]).unwrap_or("");
    let (iso, date) = match chrono::DateTime::parse_from_str(raw_date, "%a %b %d %H:%M:%S %z %Y") {
        Ok(d) => (
            d.with_timezone(&chrono::Utc)
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string(),
            d.with_timezone(&chrono::Utc).format("%Y-%m-%d").to_string(),
        ),
        Err(_) => (String::new(), String::new()),
    };
    Some(Post {
        id,
        sn,
        name,
        text: text_of(t),
        iso,
        date,
        fav: u64_of(&t["legacy"]["favorite_count"]),
        rt: u64_of(&t["legacy"]["retweet_count"]),
        reply: u64_of(&t["legacy"]["reply_count"]),
        views: u64_of(&t["views"]["count"]),
        media: media_of(t),
        imported_at: String::new(),
    })
}

/// 只收集时间线条目里的推文（避免把引用推文、推荐位里的推文也当成点赞）
fn collect_entries<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if k == "instructions" {
                    if let Some(arr) = val.as_array() {
                        for ins in arr {
                            for key in ["entries", "items"] {
                                if let Some(items) = ins[key].as_array() {
                                    for e in items {
                                        let cand = if e.get("content").is_some() {
                                            &e["content"]["itemContent"]["tweet_results"]["result"]
                                        } else {
                                            &e["item"]["itemContent"]["tweet_results"]["result"]
                                        };
                                        if cand.is_object() {
                                            out.push(cand);
                                        }
                                    }
                                }
                            }
                        }
                    }
                } else {
                    collect_entries(val, out);
                }
            }
        }
        Value::Array(arr) => {
            for it in arr {
                collect_entries(it, out);
            }
        }
        _ => {}
    }
}

pub fn parse_value(root: &Value) -> Vec<Post> {
    let mut found: Vec<&Value> = Vec::new();
    match root {
        // 扁平数组（应用导出的合并文件）：每一项就是一条推文
        Value::Array(arr) => {
            for it in arr {
                if it.get("rest_id").is_some() && it.get("legacy").is_some() {
                    found.push(it);
                }
            }
        }
        _ => collect_entries(root, &mut found),
    }

    let mut posts: Vec<Post> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for t in found {
        if let Some(p) = from_tweet(t) {
            if seen.insert(p.id.clone()) {
                posts.push(p);
            }
        }
    }
    posts
}

pub fn parse_text(text: &str) -> Result<Vec<Post>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("JSON 解析失败：{e}"))?;
    let posts = parse_value(&v);
    if posts.is_empty() {
        return Err("没有在 JSON 里找到推文，确认导出的是点赞列表原始数据".into());
    }
    Ok(posts)
}
