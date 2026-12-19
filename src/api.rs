//! HTTP 接口与路由。所有处理器都只做「取参数 → 调 store/queue/thumb → 回 JSON」，
//! 不含业务规则。

use xarch::model::Post;
use xarch::view::{BadgeKind, PostState};
use xarch::{config, thumb, util, xapi, App};  // thumb 只取 load/content_type，HTTP 封装在本文件
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::sync::Arc;
use tower::ServiceExt;
use tower_http::services::ServeDir;

const INDEX_HTML: &str = include_str!("web/index.html");
/// 前端逻辑与 Vue 运行时，都编进 exe：页面完全离线可用，也不依赖 CDN
const APP_JS: &str = include_str!("web/app.js");
const VUE_JS: &str = include_str!("web/vendor/vue.global.prod.js");

// UA 与 HTTP 客户端都在核心库里（xarch::build_client），这里不再重复定义。

/// `/api/posts` 一次最多刷新多少条
const MAX_REFRESH_IDS: usize = 500;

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
    /// 相对存档根目录的路径（`用户名/status/文件名`），没下载的媒体也占位
    files: Vec<String>,
    /// 本地视频封面，没有则为空串
    thumbs: Vec<String>,
    dl: usize,
    bytes: u64,
    md: bool,
    /// 核心库统一算出的存档状态（前端不再自己判）
    state: PostState,
    /// 徽章语义类别，前端按它上色
    badge: BadgeKind,
}

fn view(s: &xarch::store::Store, p: &Post) -> PostView {
    let (dl, bytes) = s.downloaded(p);
    let listing = s.listing(&s.post_dir(p));
    let md = s.has_md_in(p, &listing);
    let state = PostState::of(p.media.len(), dl, md, p.gone);
    let (_, badge) = state.badge();
    let base = format!("{}/status/", p.sn);
    PostView {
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
        files: s.names(p).iter().map(|n| format!("{base}{n}")).collect(),
        thumbs: p
            .media
            .iter()
            .enumerate()
            .map(|(i, _)| {
                if s.has_thumb(p, i, &listing) {
                    format!("{base}{}", s.thumb_name(p, i))
                } else {
                    String::new()
                }
            })
            .collect(),
        dl,
        bytes,
        md,
        state,
        badge,
    }
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn app_js() -> impl IntoResponse {
    (
        [
            ("content-type", "application/javascript; charset=utf-8"),
            ("cache-control", "public, max-age=3600"),
        ],
        APP_JS,
    )
}

async fn vendor_js() -> impl IntoResponse {
    (
        [
            ("content-type", "application/javascript; charset=utf-8"),
            ("cache-control", "public, max-age=604800"),
        ],
        VUE_JS,
    )
}

async fn api_health(State(app): State<Arc<App>>) -> impl IntoResponse {
    let root = app.store.read().await.root.to_string_lossy().to_string();
    Json(json!({ "ok": true, "pid": std::process::id(), "root": root }))
}

async fn api_state(State(app): State<Arc<App>>) -> impl IntoResponse {
    let (posts, root, warning) = {
        let s = app.store.read().await;
        (
            s.posts.iter().map(|p| view(&s, p)).collect::<Vec<_>>(),
            s.root.to_string_lossy().to_string(),
            s.take_warning(),
        )
    };
    Json(json!({
        "root": root,
        "downloads": app.downloads.to_string_lossy(),
        "posts": posts,
        "jobs": app.queue.open_jobs(),
        "busy": app.queue.is_busy(),
        "warning": warning,
    }))
}

/// 只刷新指定帖子：下载过程中界面用它局部更新卡片，不必每次重拉整个库
async fn api_posts(
    State(app): State<Arc<App>>,
    Query(q): Query<IdsQuery>,
) -> impl IntoResponse {
    let ids: Vec<String> = q.ids.split(',').filter(|s| !s.is_empty()).take(MAX_REFRESH_IDS).map(str::to_string).collect();
    let s = app.store.read().await;
    let posts: Vec<PostView> = s
        .posts
        .iter()
        .filter(|p| ids.iter().any(|id| id == &p.id))
        .map(|p| view(&s, p))
        .collect();
    Json(posts)
}

#[derive(Deserialize)]
struct ImportReq {
    path: Option<String>,
    text: Option<String>,
}

async fn api_import(State(app): State<Arc<App>>, Json(req): Json<ImportReq>) -> Response {
    let raw = if let Some(text) = req.text {
        text
    } else if let Some(path) = req.path {
        match tokio::fs::read_to_string(&path).await {
            Ok(t) => t,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("读取文件失败：{e}")),
        }
    } else {
        return err(StatusCode::BAD_REQUEST, "缺少 path 或 text");
    };

    // 几 MB 的 JSON 解析是纯 CPU 活，放到阻塞线程池，别卡住其它请求
    let text = raw.clone();
    let parsed = tokio::task::spawn_blocking(move || xarch::model::parse_text(&text))
        .await
        .unwrap_or_else(|e| Err(format!("解析任务异常：{e}")));
    let posts = match parsed {
        Ok(p) => p,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    let count_in = posts.len();

    let mut store = app.store.write().await;
    let (added, total) = store.merge(posts, &util::now_stamp());
    // 没有新增就不备份：重复导入同一个文件不该每次多占几 MB
    if added > 0 {
        store.backup_import(&raw);
    }
    if let Err(e) = store.save() {
        util::log(&format!("保存库索引失败：{e}"));
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("保存库索引失败：{e}"));
    }
    Json(json!({ "ok": true, "parsed": count_in, "added": added, "total": total })).into_response()
}

#[derive(Deserialize)]
struct IdsReq {
    #[serde(default)]
    ids: Vec<String>,
}

#[derive(Deserialize)]
struct IdsQuery {
    ids: String,
}

async fn api_download(State(app): State<Arc<App>>, Json(req): Json<IdsReq>) -> impl IntoResponse {
    if req.ids.is_empty() {
        return Json(json!({ "ok": false, "error": "没有选中帖子" }));
    }
    // 只排库里真实存在的帖子（纯文字帖也排：它会生成笔记）；返回里说明跳过了几条
    let ids: Vec<String> = {
        let s = app.store.read().await;
        let exists = |id: &String| s.posts.iter().any(|p| p.id == *id);
        req.ids.iter().filter(|id| exists(id)).cloned().collect()
    };
    let skipped = req.ids.len() - ids.len();
    let queued = app.queue.enqueue(&ids);
    Json(json!({ "ok": true, "queued": queued, "skipped": skipped }))
}

async fn api_progress(State(app): State<Arc<App>>) -> impl IntoResponse {
    Json(json!({ "jobs": app.queue.open_jobs(), "busy": app.queue.is_busy() }))
}

async fn api_cancel(State(app): State<Arc<App>>, req: Option<Json<IdsReq>>) -> impl IntoResponse {
    let ids = req.map(|Json(r)| r.ids).filter(|v| !v.is_empty());
    let n = app.queue.cancel(ids.as_deref());
    Json(json!({ "ok": true, "cancelled": n }))
}

async fn api_delete(State(app): State<Arc<App>>, Json(req): Json<IdsReq>) -> impl IntoResponse {
    // 正在下载的先停掉，否则删完又被写回来
    app.queue.cancel(Some(&req.ids));
    let store = app.store.read().await;
    let mut removed = 0;
    let mut failed = 0;
    for id in &req.ids {
        if let Some(p) = store.posts.iter().find(|p| &p.id == id) {
            match store.remove(p) {
                Ok(n) => removed += n,
                Err(e) => {
                    failed += 1;
                    util::log(&format!("删除失败 {id}：{e}"));
                }
            }
        }
    }
    // 笔记被删了，总览页要跟着变
    if removed > 0 {
        store.write_index();
    }
    Json(json!({ "ok": failed == 0, "removed": removed, "failed": failed }))
}

async fn api_forget(State(app): State<Arc<App>>, Json(req): Json<IdsReq>) -> impl IntoResponse {
    app.queue.cancel(Some(&req.ids));
    let mut store = app.store.write().await;
    let before = store.posts.len();
    store.posts.retain(|p| !req.ids.contains(&p.id));
    let gone = before - store.posts.len();
    if let Err(e) = store.save() {
        return err(StatusCode::INTERNAL_SERVER_ERROR, format!("保存库索引失败：{e}"));
    }
    Json(json!({ "ok": true, "removed": gone })).into_response()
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
    util::open_folder(&target);
    Json(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct SyncReq {
    text: String,
}

async fn api_sync(State(app): State<Arc<App>>, Json(req): Json<SyncReq>) -> Response {
    let spec = match xapi::parse_input(&req.text, config::cached_spec().as_ref()) {
        Ok(s) => s,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    // 粘贴的原文里带着令牌，解析完就不留了
    drop(req);
    {
        let mut s = match app.sync.lock() {
            Ok(s) => s,
            Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "状态锁异常"),
        };
        if s.running {
            return err(StatusCode::CONFLICT, "正在抓取中，稍等");
        }
        *s = xapi::Sync { running: true, msg: "连接接口…".into(), ..Default::default() };
    }
    let client = app.client.clone();
    let store = app.store.clone();
    let sync = app.sync.clone();
    tokio::spawn(async move {
        let result = xapi::fetch_all(&client, &spec, sync.clone()).await;
        match result {
            Ok(posts) => {
                // 抓取成功才缓存请求模板（不含令牌），供下次「只贴 Cookie」用
                config::save_spec(&spec);
                let outcome = {
                    let mut st = store.write().await;
                    let (added, total) = st.merge(posts, &util::now_stamp());
                    st.save().map(|_| (added, total))
                };
                if let Ok(mut s) = sync.lock() {
                    s.running = false;
                    match outcome {
                        Ok((added, total)) => {
                            s.done = true;
                            s.msg = format!("完成：新增 {added} 条，库内共 {total} 条");
                        }
                        Err(e) => s.error = format!("抓取成功，但写库失败：{e}"),
                    }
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
    Json(json!({ "ok": true })).into_response()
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

/// Web 侧的缩略图响应封装。核心库只提供 `thumb::load`（返回 Thumb），
/// 不认识 HTTP；把字节流翻成响应是 web 外壳的职责。
async fn thumb_response(
    app: &App,
    id: &str,
    idx: usize,
    force: bool,
    want_frame: bool,
) -> Response {
    if want_frame && !thumb::frame_available() {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "缺少截帧能力（桌面需要 ffmpeg，Android 需要抽帧桥）",
        )
            .into_response();
    }
    match thumb::load(app, id, idx, force, want_frame).await {
        Some(t) => (
            StatusCode::OK,
            [
                ("content-type", thumb::content_type(&t.bytes)),
                ("cache-control", "public, max-age=604800"),
            ],
            t.bytes,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn api_thumb(
    State(app): State<Arc<App>>,
    Path((id, idx)): Path<(String, usize)>,
    Query(q): Query<ThumbQuery>,
) -> Response {
    thumb_response(&app, &id, idx, flag(&q.force), flag(&q.frame)).await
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

async fn api_root(State(app): State<Arc<App>>, Json(req): Json<RootReq>) -> Response {
    let path = config::normalize(&req.path);
    if let Err(e) = std::fs::create_dir_all(&path) {
        return err(StatusCode::BAD_REQUEST, format!("无法使用这个目录：{e}"));
    }
    app.queue.cancel(None);
    let warning = {
        let mut store = app.store.write().await;
        let (fresh, warning) = xarch::store::Store::open(path.clone());
        *store = fresh;
        if let Err(e) = store.save() {
            return err(StatusCode::INTERNAL_SERVER_ERROR, format!("保存库索引失败：{e}"));
        }
        warning
    };
    config::set_root(&path);
    Json(json!({ "ok": true, "root": path.to_string_lossy(), "warning": warning })).into_response()
}

/// 退出程序。先回响应再退出，浏览器才不会看到连接被重置。
async fn api_quit() -> impl IntoResponse {
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        util::log("用户退出程序");
        std::process::exit(0);
    });
    Json(json!({ "ok": true }))
}

/// 静态文件。每次请求都按**当前**存档根目录起 ServeDir：
/// 旧实现把根目录固定在启动时，界面里「更改目录」之后图片/视频全都会 404，要重启才好。
async fn files(State(app): State<Arc<App>>, req: Request) -> Response {
    let root = app.store.read().await.root.clone();
    // 路由前缀 /files 不属于磁盘路径，转交给静态文件服务之前去掉
    let (mut parts, body) = req.into_parts();
    let path = parts.uri.path();
    if let Some(stripped) = path.strip_prefix("/files") {
        let stripped = if stripped.starts_with('/') { stripped.to_string() } else { format!("/{stripped}") };
        parts.uri = match format!("{stripped}{}", parts.uri.query().map(|q| format!("?{q}")).unwrap_or_default()).parse() {
            Ok(u) => u,
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        };
    }
    let svc = ServeDir::new(root);
    match svc.oneshot(Request::from_parts(parts, body)).await {
        Ok(res) => res.into_response(),
        Err(e) => {
            util::log(&format!("静态文件服务异常：{e}"));
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

fn host_ok(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "127.0.0.1"
        || h.starts_with("127.0.0.1:")
        || h == "localhost"
        || h.starts_with("localhost:")
        || h == "[::1]"
        || h.starts_with("[::1]:")
}

/// 同源校验：Host 必须是本机（防 DNS 重绑定）；写操作带 Origin 时必须与 Host 一致（防跨站请求）。
/// 读取不检查 Origin：浏览器同源策略本来就挡住了跨站读响应。
fn guard(host: &str, origin: Option<&str>, is_write: bool) -> bool {
    if !host_ok(host) {
        return false;
    }
    if !is_write {
        return true;
    }
    match origin {
        None => true,
        Some(o) => {
            let o = o.trim_end_matches('/');
            o == format!("http://{host}") || o == format!("https://{host}")
        }
    }
}

fn security_headers(headers: &mut HeaderMap) {
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert("referrer-policy", "no-referrer".parse().unwrap());
    headers.insert("x-frame-options", "DENY".parse().unwrap());
    // Vue 在运行时用 new Function 编译模板，脚本策略必须放开 eval；页面本身没有内联脚本和内联事件属性。
    // 真正要防的是「把数据发到别处」，所以 connect/img/media 都锁死在同源。
    headers.insert(
        "content-security-policy",
        "default-src 'self'; img-src 'self' data:; media-src 'self' blob:; style-src 'self' 'unsafe-inline'; \
         script-src 'self' 'unsafe-eval'; connect-src 'self'; object-src 'none'; base-uri 'none'; \
         form-action 'none'; frame-ancestors 'none'"
            .parse()
            .unwrap(),
    );
}

async fn guard_middleware(req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host = headers.get(axum::http::header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let origin = headers.get(axum::http::header::ORIGIN).and_then(|h| h.to_str().ok());
    let is_write = req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD;
    if !guard(host, origin, is_write) {
        return err(StatusCode::FORBIDDEN, "拒绝跨站请求");
    }
    let mut res = next.run(req).await;
    security_headers(res.headers_mut());
    res
}

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/app.js", get(app_js))
        .route("/vendor/vue.js", get(vendor_js))
        // 没有图标文件；显式应答，免得浏览器每次都记一条 404
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/health", get(api_health))
        .route("/api/state", get(api_state))
        .route("/api/posts", get(api_posts))
        .route("/api/import", post(api_import))
        .route("/api/download", post(api_download))
        .route("/api/progress", get(api_progress))
        .route("/api/cancel", post(api_cancel))
        .route("/api/delete", post(api_delete))
        .route("/api/forget", post(api_forget))
        .route("/api/reveal", post(api_reveal))
        .route("/api/root", post(api_root))
        .route("/api/candidates", get(api_candidates))
        .route("/api/sync", post(api_sync))
        .route("/api/sync-status", get(api_sync_status))
        .route("/api/thumb/{id}/{idx}", get(api_thumb))
        .route("/api/quit", post(api_quit))
        .route("/files/{*path}", axum::routing::any(files))
        .layer(middleware::from_fn(guard_middleware))
        .layer(DefaultBodyLimit::max(128 * 1024 * 1024))
        .with_state(app)
}

// build_client 已移到 xarch 核心库（src/lib.rs），Web 版与原生版共用同一份配置。

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_must_be_loopback() {
        assert!(host_ok("127.0.0.1:4321"));
        assert!(host_ok("localhost:4321"));
        assert!(host_ok("[::1]:4321"));
        assert!(!host_ok("evil.example:4321"), "DNS 重绑定过来的请求 Host 不是本机");
        assert!(!host_ok("127.0.0.1.evil.example"));
        assert!(!host_ok(""));
    }

    #[test]
    fn cross_origin_writes_are_rejected() {
        // 没带 Origin（同源表单/本机 curl）→ 放行
        assert!(guard("127.0.0.1:4321", None, true));
        // 同源 Origin → 放行
        assert!(guard("127.0.0.1:4321", Some("http://127.0.0.1:4321"), true));
        // 别的网站发起的写请求 → 拒绝
        assert!(!guard("127.0.0.1:4321", Some("https://evil.example"), true));
        assert!(!guard("127.0.0.1:4321", Some("null"), true));
        // 读取也要求 Host 是本机
        assert!(!guard("evil.example", None, false));
    }

    #[test]
    fn headers_are_parseable() {
        let mut h = HeaderMap::new();
        security_headers(&mut h);
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h["x-frame-options"], "DENY");
        assert!(h["content-security-policy"].to_str().unwrap().contains("connect-src 'self'"));
    }
}
