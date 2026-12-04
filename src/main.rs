#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

mod jobs;
mod model;
mod store;
mod xapi;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{Html, IntoResponse},
    routing::{get, post},
    Json, Router,
};
use jobs::{Job, Jobs};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use store::Store;
use tokio::sync::{RwLock, Semaphore};
use tower_http::services::ServeDir;

const INDEX_HTML: &str = include_str!("web/index.html");

struct App {
    store: Arc<RwLock<Store>>,
    jobs: Arc<Jobs>,
    client: reqwest::Client,
    downloads: PathBuf,
    sync: Arc<Mutex<xapi::Sync>>,
    thumb_sem: Arc<Semaphore>,
}

#[derive(Serialize)]
struct MediaView {
    kind: String,
    ext: String,
    w: u64,
    h: u64,
}

#[derive(Serialize)]
struct PostView {
    id: String,
    sn: String,
    name: String,
    text: String,
    date: String,
    iso: String,
    fav: u64,
    rt: u64,
    reply: u64,
    views: u64,
    media: Vec<MediaView>,
    files: Vec<String>,
    thumbs: Vec<String>,
    dl: usize,
    bytes: u64,
    md: bool,
    dir: String,
}

fn user_home() -> PathBuf {
    std::env::var("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn log(msg: &str) {
    use std::io::Write;
    let line = format!("[{}] {}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(exe_dir().join("x-archive.log"))
    {
        let _ = f.write_all(line.as_bytes());
    }
}

fn config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("xpm-config.json")
}

#[derive(Serialize, Deserialize, Default)]
struct Config {
    #[serde(default)]
    root: String,
    #[serde(default)]
    gql_path: String,
    #[serde(default)]
    gql_variables: String,
    #[serde(default)]
    gql_features: String,
}

fn load_config() -> Config {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Config>(&t).ok())
        .unwrap_or_default()
}

fn write_config(cfg: &Config) {
    if let Ok(text) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(config_path(), text);
    }
}

fn load_cached_spec() -> Option<xapi::Spec> {
    let cfg = load_config();
    if cfg.gql_features.is_empty() || cfg.gql_path.is_empty() {
        return None;
    }
    Some(xapi::Spec {
        base: "https://x.com".into(),
        path: cfg.gql_path,
        variables: cfg.gql_variables,
        features: cfg.gql_features,
        auth_token: String::new(),
        ct0: String::new(),
    })
}

fn save_cached_spec(spec: &xapi::Spec) {
    let mut cfg = load_config();
    cfg.gql_path = spec.path.clone();
    cfg.gql_variables = spec.variables.clone();
    cfg.gql_features = spec.features.clone();
    write_config(&cfg);
}

fn load_root() -> PathBuf {
    if let Ok(root) = std::env::var("XPM_ROOT") {
        if !root.is_empty() {
            return PathBuf::from(root);
        }
    }
    if let Ok(text) = std::fs::read_to_string(config_path()) {
        if let Ok(cfg) = serde_json::from_str::<Config>(&text) {
            if !cfg.root.is_empty() {
                return PathBuf::from(cfg.root);
            }
        }
    }
    let base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("x-likes")
}

fn save_root(root: &Path) {
    let mut cfg = load_config();
    cfg.root = root.to_string_lossy().to_string();
    write_config(&cfg);
}

fn downloads_dir() -> PathBuf {
    if let Some(p) = dirs::download_dir() {
        if p.is_dir() {
            return p;
        }
    }
    let home = user_home();
    for name in ["Downloads", "下载"] {
        let p = home.join(name);
        if p.is_dir() {
            return p;
        }
    }
    home.join("Downloads")
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn api_state(State(app): State<Arc<App>>) -> impl IntoResponse {
    let store = app.store.read().await;
    let mut posts = Vec::with_capacity(store.posts.len());
    for p in &store.posts {
        let (dl, bytes) = store.downloaded(p);
        let dir = store.post_dir(p);
        let names = store.names(p);
        let files: Vec<String> = names
            .iter()
            .map(|n| format!("{}/status/{}", p.sn, n))
            .collect();
        let thumbs: Vec<String> = p
            .media
            .iter()
            .enumerate()
            .map(|(i, _)| {
                if store.has_thumb(p, i) {
                    format!("{}/status/{}", p.sn, store.thumb_name(p, i))
                } else {
                    String::new()
                }
            })
            .collect();
        posts.push(PostView {
            id: p.id.clone(),
            sn: p.sn.clone(),
            name: p.name.clone(),
            text: p.text.clone(),
            date: p.date.clone(),
            iso: p.iso.clone(),
            fav: p.fav,
            rt: p.rt,
            reply: p.reply,
            views: p.views,
            media: p
                .media
                .iter()
                .map(|m| MediaView {
                    kind: m.kind.clone(),
                    ext: m.ext.clone(),
                    w: m.w,
                    h: m.h,
                })
                .collect(),
            files,
            thumbs,
            dl,
            bytes,
            md: store.has_md(p),
            dir: dir.to_string_lossy().to_string(),
        });
    }
    Json(json!({
        "root": store.root.to_string_lossy(),
        "downloads": app.downloads.to_string_lossy(),
        "posts": posts,
        "jobs": app.jobs.snapshot(),
        "busy": app.jobs.is_busy(),
    }))
}

#[derive(Deserialize)]
struct ImportReq {
    path: Option<String>,
    text: Option<String>,
}

async fn api_import(State(app): State<Arc<App>>, Json(req): Json<ImportReq>) -> impl IntoResponse {
    let raw = if let Some(text) = req.text {
        text
    } else if let Some(path) = req.path {
        match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": format!("读取文件失败：{e}")})),
                )
                    .into_response()
            }
        }
    } else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "缺少 path 或 text"})),
        )
            .into_response();
    };

    let posts = match model::parse_text(&raw) {
        Ok(p) => p,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response()
        }
    };
    let count_in = posts.len();
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let mut store = app.store.write().await;
    let (added, total) = store.merge(posts, &now);
    std::fs::create_dir_all(store.data_dir()).ok();
    let _ = std::fs::write(
        store.data_dir().join(format!(
            "import-{}.json",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        )),
        &raw,
    );
    store.save();
    Json(json!({"ok": true, "parsed": count_in, "added": added, "total": total})).into_response()
}

#[derive(Deserialize)]
struct IdsReq {
    ids: Vec<String>,
}

async fn api_download(State(app): State<Arc<App>>, Json(req): Json<IdsReq>) -> impl IntoResponse {
    if req.ids.is_empty() {
        return Json(json!({"ok": false, "error": "没有选中帖子"}));
    }
    jobs::start(
        app.store.clone(),
        app.jobs.clone(),
        app.client.clone(),
        req.ids.clone(),
    )
    .await;
    Json(json!({"ok": true, "queued": req.ids.len()}))
}

async fn api_progress(State(app): State<Arc<App>>) -> impl IntoResponse {
    let jobs: Vec<Job> = app.jobs.snapshot();
    Json(json!({"jobs": jobs, "busy": app.jobs.is_busy()}))
}

async fn api_delete(State(app): State<Arc<App>>, Json(req): Json<IdsReq>) -> impl IntoResponse {
    let store = app.store.read().await;
    let mut removed = 0;
    for id in &req.ids {
        if let Some(p) = store.posts.iter().find(|p| &p.id == id) {
            if store.remove(p).is_ok() {
                removed += 1;
            }
        }
    }
    Json(json!({"ok": true, "removed": removed}))
}

async fn api_forget(State(app): State<Arc<App>>, Json(req): Json<IdsReq>) -> impl IntoResponse {
    let mut store = app.store.write().await;
    let before = store.posts.len();
    store.posts.retain(|p| !req.ids.contains(&p.id));
    let gone = before - store.posts.len();
    store.save();
    Json(json!({"ok": true, "removed": gone}))
}

async fn api_reveal(State(app): State<Arc<App>>, Json(req): Json<IdsReq>) -> impl IntoResponse {
    let target = {
        let store = app.store.read().await;
        store
            .posts
            .iter()
            .find(|p| req.ids.first().map(|i| i == &p.id).unwrap_or(false))
            .map(|p| store.post_dir(p))
            .unwrap_or_else(|| store.root.clone())
    };
    let _ = std::fs::create_dir_all(&target);
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(&target).spawn();
    }
    Json(json!({"ok": true}))
}

#[derive(Deserialize)]
struct SyncReq {
    text: String,
}

async fn api_sync(State(app): State<Arc<App>>, Json(req): Json<SyncReq>) -> impl IntoResponse {
    let spec = match xapi::parse_input(&req.text, load_cached_spec().as_ref()) {
        Ok(s) => s,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    };
    {
        let mut s = match app.sync.lock() {
            Ok(s) => s,
            Err(_) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": "状态锁异常"})))
                    .into_response()
            }
        };
        if s.running {
            return (StatusCode::CONFLICT, Json(json!({"error": "正在抓取中，稍等"}))).into_response();
        }
        *s = xapi::Sync { running: true, msg: "连接接口…".into(), ..Default::default() };
    }
    let client = app.client.clone();
    let store = app.store.clone();
    let sync = app.sync.clone();
    let spec_for_task = spec.clone();
    tokio::spawn(async move {
        let result = xapi::fetch_all(&client, &spec_for_task, sync.clone()).await;
        match result {
            Ok(posts) => {
                save_cached_spec(&spec_for_task);
                let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
                let mut st = store.write().await;
                let (added, total) = st.merge(posts, &now);
                st.save();
                if let Ok(mut s) = sync.lock() {
                    s.running = false;
                    s.done = true;
                    s.msg = format!("完成：新增 {added} 条，库内共 {total} 条");
                }
            }
            Err(e) => {
                if let Ok(mut s) = sync.lock() {
                    s.running = false;
                    s.error = e;
                }
            }
        }
    });
    Json(json!({"ok": true})).into_response()
}

async fn api_sync_status(State(app): State<Arc<App>>) -> impl IntoResponse {
    let s = app.sync.lock().map(|s| {
        json!({
            "running": s.running,
            "done": s.done,
            "pages": s.pages,
            "posts": s.posts,
            "msg": s.msg,
            "error": s.error,
        })
    }).unwrap_or_else(|_| json!({"running": false, "error": "状态锁异常"}));
    Json(s)
}

/// 预览图：本地已有就用本地；否则取 X 官方缩略图；再不行就从视频里截一帧
/// （本地文件直接解码，没下载过的走 HTTP Range 只读一小段，不会整段下载）。
#[derive(Deserialize, Default)]
struct ThumbQuery {
    #[serde(default)]
    force: Option<String>,
    #[serde(default)]
    frame: Option<String>,
}

fn flag(v: &Option<String>) -> bool {
    matches!(v.as_deref(), Some("1") | Some("true") | Some("yes"))
}

/// Windows 上 CREATE_NO_WINDOW：GUI 程序里起控制台子进程会闪一下黑框，加上这个就不闪了
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(target_os = "windows")]
fn quiet(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";

/// 找 ffmpeg：环境变量 → exe 同目录 → 系统 PATH
fn ffmpeg_bin() -> Option<&'static str> {
    static CACHE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut cands: Vec<PathBuf> = Vec::new();
            if let Ok(p) = std::env::var("XPM_FFMPEG") {
                if !p.trim().is_empty() {
                    cands.push(PathBuf::from(p));
                }
            }
            let dir = exe_dir();
            cands.push(dir.join("ffmpeg.exe"));
            cands.push(dir.join("bin").join("ffmpeg.exe"));
            cands.push(dir.join("tools").join("ffmpeg.exe"));
            for p in cands {
                if p.is_file() {
                    return Some(p.to_string_lossy().to_string());
                }
            }
            let mut probe = std::process::Command::new("ffmpeg");
            probe
                .arg("-version")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            #[cfg(target_os = "windows")]
            quiet(&mut probe);
            let ok = probe.status().map(|s| s.success()).unwrap_or(false);
            if ok {
                Some("ffmpeg".to_string())
            } else {
                None
            }
        })
        .as_deref()
}

/// 截一帧存成 jpg。input 可以是本地路径，也可以是 mp4 直链（远端时只读需要的片段）。
async fn extract_frame(input: &str, out: &Path, remote: bool) -> bool {
    let Some(bin) = ffmpeg_bin() else {
        return false;
    };
    if let Some(dir) = out.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    let tmp = out.with_file_name(format!(
        "{}.part.jpg",
        out.file_stem().and_then(|s| s.to_str()).unwrap_or("thumb")
    ));
    for ts in ["1", "0"] {
        let mut cmd = tokio::process::Command::new(bin);
        cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
        if remote {
            cmd.args(["-user_agent", UA])
                .args(["-headers", "Referer: https://x.com/\r\n"]);
        }
        cmd.args(["-ss", ts, "-i", input, "-frames:v", "1"])
            .args(["-vf", "scale=720:-2", "-q:v", "3"])
            .arg(&tmp);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(CREATE_NO_WINDOW);
        // 超时/请求中断时把 ffmpeg 一并杀掉，避免后台残留
        cmd.kill_on_drop(true);
        let done = tokio::time::timeout(std::time::Duration::from_secs(30), cmd.status()).await;
        if matches!(done, Ok(Ok(s)) if s.success()) {
            if let Ok(md) = tokio::fs::metadata(&tmp).await {
                if md.len() > 1024 {
                    let _ = tokio::fs::rename(&tmp, out).await;
                    return true;
                }
            }
        }
    }
    let _ = tokio::fs::remove_file(&tmp).await;
    false
}

async fn fetch_remote(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let resp = client
        .get(url)
        .header("User-Agent", UA)
        .header("Referer", "https://x.com/")
        .timeout(std::time::Duration::from_secs(20))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if bytes.is_empty() {
        None
    } else {
        Some(bytes.to_vec())
    }
}

async fn frame_from(
    local_video: &Option<PathBuf>,
    remote_video: &str,
    local_out: &Path,
    cache_out: &Path,
) -> Option<Vec<u8>> {
    if let Some(v) = local_video {
        if tokio::fs::metadata(v)
            .await
            .map(|m| m.len() > 0)
            .unwrap_or(false)
            && extract_frame(&v.to_string_lossy(), local_out, false).await
        {
            if let Ok(b) = tokio::fs::read(local_out).await {
                if !b.is_empty() {
                    return Some(b);
                }
            }
        }
    }
    if !remote_video.is_empty() && extract_frame(remote_video, cache_out, true).await {
        if let Ok(b) = tokio::fs::read(cache_out).await {
            if !b.is_empty() {
                return Some(b);
            }
        }
    }
    None
}

async fn api_thumb(
    State(app): State<Arc<App>>,
    axum::extract::Path((id, idx)): axum::extract::Path<(String, usize)>,
    axum::extract::Query(q): axum::extract::Query<ThumbQuery>,
) -> axum::response::Response {
    let force = flag(&q.force);
    let want_frame = flag(&q.frame);

    let (mut candidates, cache_path, url, local_video, remote_video) = {
        let s = app.store.read().await;
        let Some(p) = s.posts.iter().find(|x| x.id == id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let Some(m) = p.media.get(idx) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let cache_path = s
            .data_dir()
            .join("thumbs")
            .join(format!("{}_{:02}.jpg", p.id, idx + 1));
        let local_thumb = s.post_dir(p).join(s.thumb_name(p, idx));
        let local_video = s.names(p).get(idx).map(|n| s.post_dir(p).join(n));
        let remote_video = if m.ext == "mp4" { m.best.clone() } else { String::new() };
        let url = if !m.thumb.is_empty() {
            format!("{}?name=small", m.thumb.split('?').next().unwrap_or(&m.thumb))
        } else if m.kind == "photo" {
            let base = m.best.split('?').next().unwrap_or(&m.best).to_string();
            format!("{base}?name=small")
        } else {
            String::new()
        };
        (vec![local_thumb, cache_path.clone()], cache_path, url, local_video, remote_video)
    };

    let miss = cache_path.with_extension("miss");
    if force {
        let _ = tokio::fs::remove_file(&candidates[0]).await;
        let _ = tokio::fs::remove_file(&candidates[1]).await;
        let _ = tokio::fs::remove_file(&miss).await;
    } else {
        for path in &candidates {
            if let Ok(bytes) = tokio::fs::read(path).await {
                if !bytes.is_empty() {
                    return image_response(bytes);
                }
            }
        }
        // 失败标记：12 小时内不再重试（帖子被删、限流时不至于每次刷新都打一遍）
        if let Ok(md) = std::fs::metadata(&miss) {
            if md.modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map(|d| d < std::time::Duration::from_secs(12 * 3600))
                .unwrap_or(false)
            {
                return StatusCode::NOT_FOUND.into_response();
            }
        }
    }

    if want_frame && ffmpeg_bin().is_none() {
        return (StatusCode::NOT_IMPLEMENTED, "缺少 ffmpeg，无法截帧").into_response();
    }

    let _permit = app.thumb_sem.acquire().await.ok();
    if !force {
        for path in &candidates {
            if let Ok(bytes) = tokio::fs::read(path).await {
                if !bytes.is_empty() {
                    return image_response(bytes);
                }
            }
        }
    }

    // 明确要截帧（或压根没有官方缩略图）时先截帧，否则官方图优先
    let frame_first = want_frame || url.is_empty();
    let mut bytes: Option<Vec<u8>> = None;
    let mut from_net = false;

    if frame_first {
        bytes = frame_from(&local_video, &remote_video, &candidates[0], &cache_path).await;
    }
    if bytes.is_none() && !url.is_empty() {
        bytes = fetch_remote(&app.client, &url).await;
        from_net = bytes.is_some();
    }
    if bytes.is_none() && !frame_first {
        bytes = frame_from(&local_video, &remote_video, &candidates[0], &cache_path).await;
    }

    let Some(data) = bytes else {
        let _ = std::fs::write(&miss, b"");
        return StatusCode::NOT_FOUND.into_response();
    };

    if from_net {
        if let Some(dir) = cache_path.parent() {
            let _ = tokio::fs::create_dir_all(dir).await;
        }
        let tmp = cache_path.with_extension("part");
        if tokio::fs::write(&tmp, &data).await.is_ok() {
            let _ = tokio::fs::rename(&tmp, &cache_path).await;
        }
        let _ = std::fs::remove_file(&miss);
    }
    image_response(data)
}

fn image_response(bytes: Vec<u8>) -> axum::response::Response {
    (
        StatusCode::OK,
        [
            ("content-type", "image/jpeg"),
            ("cache-control", "public, max-age=604800"),
        ],
        bytes,
    )
        .into_response()
}

async fn api_candidates(State(app): State<Arc<App>>) -> impl IntoResponse {
    let mut list = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&app.downloads) {
        for e in rd.flatten() {
            let path = e.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Ok(md) = e.metadata() else { continue };
            if md.len() < 512 {
                continue;
            }
            let modified = md
                .modified()
                .ok()
                .map(|t| {
                    let dt: chrono::DateTime<chrono::Local> = t.into();
                    dt.format("%Y-%m-%d %H:%M").to_string()
                })
                .unwrap_or_default();
            list.push(json!({
                "path": path.to_string_lossy(),
                "name": e.file_name().to_string_lossy(),
                "size": md.len(),
                "modified": modified,
            }));
        }
    }
    list.sort_by(|a, b| b["modified"].as_str().cmp(&a["modified"].as_str()));
    Json(list)
}

#[derive(Deserialize)]
struct RootReq {
    path: String,
}

async fn api_root(State(app): State<Arc<App>>, Json(req): Json<RootReq>) -> impl IntoResponse {
    let path = PathBuf::from(&req.path);
    std::fs::create_dir_all(&path).ok();
    let mut store = app.store.write().await;
    *store = Store::new(path.clone());
    store.save();
    save_root(&path);
    Json(json!({"ok": true, "root": path.to_string_lossy()}))
}

fn build_client() -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/157.0.0.0 Safari/537.36",
        );
    // 尊重系统代理（有 HTTP(S)_PROXY 时走代理，没有就直连）
    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(val) = std::env::var(key) {
            if !val.trim().is_empty() {
                if let Ok(proxy) = reqwest::Proxy::all(val.trim()) {
                    let no_proxy = reqwest::NoProxy::from_env()
                        .or_else(|| reqwest::NoProxy::from_string("127.0.0.1,localhost,::1"));
                    builder = builder.proxy(proxy.no_proxy(no_proxy));
                }
                break;
            }
        }
    }
    builder.build().expect("http client")
}

fn open_browser(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        quiet(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

#[tokio::main]
async fn main() {
    let root = load_root();
    std::fs::create_dir_all(&root).ok();
    println!("存档目录：{}", root.display());

    let store = Store::new(root.clone());
    let app = Arc::new(App {
        store: Arc::new(RwLock::new(store)),
        jobs: Arc::new(Jobs::default()),
        client: build_client(),
        downloads: downloads_dir(),
        sync: Arc::new(Mutex::new(xapi::Sync::default())),
        thumb_sem: Arc::new(Semaphore::new(6)),
    });

    let router = Router::new()
        .route("/", get(index))
        .route("/api/state", get(api_state))
        .route("/api/import", post(api_import))
        .route("/api/download", post(api_download))
        .route("/api/progress", get(api_progress))
        .route("/api/delete", post(api_delete))
        .route("/api/forget", post(api_forget))
        .route("/api/reveal", post(api_reveal))
        .route("/api/root", post(api_root))
        .route("/api/candidates", get(api_candidates))
        .route("/api/sync", post(api_sync))
        .route("/api/sync-status", get(api_sync_status))
        .route("/api/thumb/{id}/{idx}", get(api_thumb))
        .nest_service("/files", ServeDir::new(root.clone()))
        .layer(DefaultBodyLimit::max(128 * 1024 * 1024))
        .with_state(app);

    std::panic::set_hook(Box::new(|info| {
        log(&format!("panic: {info}"));
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind 127.0.0.1");
    let addr = listener.local_addr().unwrap();
    let url = format!("http://127.0.0.1:{}", addr.port());
    println!("打开界面：{url}");
    log(&format!("启动 root={} url={url}", root.display()));
    if !std::env::args().any(|a| a == "--no-open") && std::env::var("XPM_NOOPEN").is_err() {
        open_browser(&url);
    }

    axum::serve(listener, router).await.unwrap();
}
