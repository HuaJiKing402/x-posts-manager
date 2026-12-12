//! 预览图管线。按「画面越真实越好」的顺序找：
//!
//! 1. **自己的本地文件**（照片、动图已下载）——最高清晰度，零网络；
//! 2. **视频的官方封面**（下载时落盘的 `<id>_<nn>_thumb.jpg`）；
//! 3. **本媒体的缓存**（`_data/thumbs/<id>_<nn>.jpg`，可能是上次的官方图或截帧）；
//! 4. **同帖首图**——视频没有官方封面时，拿同一条帖子里已下载的图片顶上，
//!    这是实测最常见的缺口（库里的视频 79% 没有官方封面）；
//! 5. **官方缩略图**（pbs 直链，取到会写进缓存）；
//! 6. **截帧**（桌面走 ffmpeg 进程，Android 走系统解码器）。
//!
//! 只认 `kind`/`ext` 与磁盘上的文件，不碰 HTTP 语义——Web 版和原生版共用这一份，
//! 各自决定怎么把字节交给自己的界面。
//!
//! `force`：无视缓存与 miss 标记重新取；`want_frame`：优先截帧（强制换封面用）。

use crate::model::Post;
use crate::store::Store;
use crate::util;
use crate::App;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::path::{Path, PathBuf};
use std::time::Duration;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";
/// 取不到的预览图多久内不再重试
const MISS_TTL: Duration = Duration::from_secs(12 * 3600);

/// 画面来源。界面可据此决定要不要提示「这是同帖图」之类的信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// 帖子目录里自己的图片文件
    Local,
    /// 视频下载时落盘的官方封面
    Cover,
    /// `_data/thumbs` 里的缓存
    Cache,
    /// 同帖另一张图片（没有官方封面时的兜底）
    Sibling,
    /// 现场拉下来的官方缩略图
    Official,
    /// 视频截帧
    Frame,
}

/// 一张预览图。`bytes` 可能是 jpeg / png / webp / gif，调用方按 `content_type` 判断。
#[derive(Debug, Clone)]
pub struct Thumb {
    pub bytes: Vec<u8>,
    pub source: Source,
}

impl Thumb {
    /// 是否来自视频截帧：是的话可以把它写回封面位置。
    pub fn via_frame(&self) -> bool {
        self.source == Source::Frame
    }
}

/// 一条媒体的取图上下文。候选本地文件按优先级排好，网络部分单独放在后面。
pub(crate) struct Target {
    local: Vec<(PathBuf, Source)>,
    cache: PathBuf,
    miss: PathBuf,
    official: String,
    local_video: Option<PathBuf>,
    remote_video: String,
}

fn image_ext(ext: &str) -> bool {
    matches!(ext, "jpg" | "jpeg" | "png" | "webp" | "gif")
}

fn read_nonempty(path: &Path) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        None
    } else {
        Some(bytes)
    }
}

fn miss_is_fresh(miss: &Path) -> bool {
    std::fs::metadata(miss)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| d < MISS_TTL)
        .unwrap_or(false)
}

/// 按 magic bytes 判断图片类型。以前一律写 `image/jpeg`：
/// 照片原文件可能是 png/webp，同帖首图更可能是 gif——类型报错会让浏览器走 sniff。
pub fn content_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/jpeg"
    }
}

/// 组装取图上下文。文件是否存在用目录清单缓存判断，免得每条媒体都 stat。
pub(crate) fn target_for(s: &Store, p: &Post, idx: usize) -> Option<Target> {
    let m = p.media.get(idx)?;
    let dir = s.post_dir(p);
    let files = s.listing(&dir);
    let has = |name: &str| files.get(name).copied().unwrap_or(0) > 0;

    let names = s.names(p);
    let mut local = Vec::new();

    // 1. 自己就是图片：直接读原文件
    if image_ext(&m.ext) && has(&names[idx]) {
        let path = dir.join(&names[idx]);
        local.push((path, Source::Local));
    }
    // 2. 视频下载时落盘的官方封面
    if !m.thumb.is_empty() {
        let name = s.thumb_name(p, idx);
        if has(&name) {
            local.push((dir.join(name), Source::Cover));
        }
    }
    // 3. 之前取过的缓存（官方图或截帧）
    let cache = s.thumbs_dir().join(format!("{}_{:02}.jpg", p.id, idx + 1));
    if read_nonempty(&cache).is_some() {
        local.push((cache.clone(), Source::Cache));
    }
    // 4. 同帖首图：只在没有自己的画面时才有意义，但预先算好，命中即用
    if !local.iter().any(|(_, src)| matches!(src, Source::Local)) {
        for (i, name) in names.iter().enumerate() {
            if i != idx && image_ext(&p.media[i].ext) && has(name) {
                local.push((dir.join(name), Source::Sibling));
                break;
            }
        }
    }

    let base = |u: &str| u.split('?').next().unwrap_or(u).to_string();
    let official = if !m.thumb.is_empty() {
        format!("{}?name=small", base(&m.thumb))
    } else if m.kind == "photo" {
        format!("{}?name=small", base(&m.best))
    } else {
        String::new()
    };

    Some(Target {
        local,
        miss: cache.with_extension("miss"),
        cache,
        official,
        local_video: names
            .get(idx)
            .filter(|_| m.ext == "mp4" && has(&names[idx]))
            .map(|n| dir.join(n)),
        remote_video: if m.ext == "mp4" { m.best.clone() } else { String::new() },
    })
}

fn read_local(candidates: &[(PathBuf, Source)]) -> Option<Thumb> {
    candidates.iter().find_map(|(path, src)| {
        read_nonempty(path).map(|bytes| Thumb { bytes, source: *src })
    })
}

async fn fetch_remote(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let resp = client
        .get(url)
        .header("User-Agent", UA)
        .header("Referer", "https://x.com/")
        .timeout(Duration::from_secs(20))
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

/// 截一帧存成 jpg。input 可以是本地路径，也可以是 mp4 直链（远端时只读需要的片段）。
#[cfg(not(target_os = "android"))]
async fn extract_frame(input: &str, out: &Path, remote: bool) -> bool {
    let Some(bin) = util::ffmpeg_bin() else {
        return false;
    };
    if let Some(dir) = out.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    let tmp = out.with_extension("part.jpg");
    // 先试第 1 秒（避开黑场淡入），视频太短就退回第 0 秒
    for ts in ["1", "0"] {
        let mut cmd = tokio::process::Command::new(&bin);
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
        cmd.creation_flags(util::CREATE_NO_WINDOW);
        // 超时/请求中断时把 ffmpeg 一并杀掉，避免后台残留
        cmd.kill_on_drop(true);
        let done = tokio::time::timeout(Duration::from_secs(30), cmd.status()).await;
        if matches!(done, Ok(Ok(s)) if s.success()) {
            if let Ok(md) = tokio::fs::metadata(&tmp).await {
                if md.len() > 1024 && util::rename_retry_async(&tmp, out).await.is_ok() {
                    return true;
                }
            }
        }
    }
    let _ = tokio::fs::remove_file(&tmp).await;
    false
}

/// Android：同样的「抽一帧」语义，但不调用外部进程，直接用系统解码器。
///
/// 只处理本地文件：`MediaMetadataRetriever.setDataSource(String)` 对远程直链需要额外
/// header，我们的 pbs 链接还要 User-Agent/Referer，成功率低，所以未下载的视频在
/// Android 上直接走官方图或占位（返回 false，由上层兜底）。
#[cfg(target_os = "android")]
async fn extract_frame(input: &str, out: &Path, _remote: bool) -> bool {
    if !crate::android_thumb::ready() {
        return false;
    }
    let (input, out) = (input.to_string(), out.to_path_buf());
    tokio::task::spawn_blocking(move || {
        crate::android_thumb::frame(Path::new(&input), &out, 1_000_000, 720)
    })
    .await
    .unwrap_or(false)
}

/// 当前平台有没有截帧能力（决定要不要尝试、以及 Web 端要不要回 501）。
pub fn frame_available() -> bool {
    #[cfg(not(target_os = "android"))]
    {
        util::ffmpeg_bin().is_some()
    }
    #[cfg(target_os = "android")]
    {
        crate::android_thumb::ready()
    }
}

/// 取一张预览图。`None` = 这条媒体没有任何可用画面（并已写 miss 标记）。
pub async fn load(app: &App, id: &str, idx: usize, force: bool, want_frame: bool) -> Option<Thumb> {
    let target = {
        let s = app.store.read().await;
        let p = s.posts.iter().find(|x| x.id == id)?;
        target_for(&s, p, idx)?
    };

    if !force {
        if let Some(t) = read_local(&target.local) {
            return Some(t);
        }
        // 失败标记：12 小时内不再重试（帖子被删、限流时不至于每次刷新都打一遍）
        if miss_is_fresh(&target.miss) {
            return None;
        }
    }

    let _permit = app.thumb_sem.acquire().await.ok();
    // 等信号量的时候可能已被别的请求取回来
    if !force {
        if let Some(t) = read_local(&target.local) {
            return Some(t);
        }
    }

    let can_frame = frame_available();
    // 明确要截帧（或压根没有官方缩略图）时先截帧，否则官方图优先
    let frame_first = (want_frame && can_frame) || target.official.is_empty();

    let mut framed = false;
    if can_frame && (frame_first || target.official.is_empty()) {
        framed = try_frame(&target, want_frame).await;
    }
    if framed {
        if let Some(bytes) = read_nonempty(&target.cache) {
            if let Some(cover) = target
                .local
                .iter()
                .find(|(_, s)| *s == Source::Cover)
                .map(|(p, _)| p.clone())
            {
                replace_cover(app, &target, &cover, &bytes).await;
            }
            return Some(Thumb { bytes, source: Source::Frame });
        }
    }
    if !target.official.is_empty() {
        if let Some(bytes) = fetch_remote(&app.client, &target.official).await {
            if util::write_atomic(&target.cache, &bytes).is_ok() {
                let _ = std::fs::remove_file(&target.miss);
            }
            return Some(Thumb { bytes, source: Source::Official });
        }
    }
    if can_frame && !framed {
        if try_frame(&target, want_frame).await {
            if let Some(bytes) = read_nonempty(&target.cache) {
                if let Some(cover) = target
                    .local
                    .iter()
                    .find(|(_, s)| *s == Source::Cover)
                    .map(|(p, _)| p.clone())
                {
                    replace_cover(app, &target, &cover, &bytes).await;
                }
                return Some(Thumb { bytes, source: Source::Frame });
            }
        }
    }

    let _ = std::fs::write(&target.miss, b"");
    None
}

/// 本地文件或 mp4 直链里截一帧，落到缓存。远端只读需要的片段，不会整段下载。
///
/// `allow_remote=false` 时只截本地文件：远端截帧要为每个视频跑一次 ffmpeg + Range 请求，
/// 卡片一屏有十几张，全部排队会把后台 worker 堵住几十秒，别的图也出不来。
/// 列表页因此只吃本地截帧，详情页才允许远端（`want_frame=true`）。
async fn try_frame(t: &Target, allow_remote: bool) -> bool {
    if let Some(v) = &t.local_video {
        if std::fs::metadata(v).map(|m| m.len() > 0).unwrap_or(false)
            && extract_frame(&v.to_string_lossy(), &t.cache, false).await
        {
            return true;
        }
    }
    allow_remote && !t.remote_video.is_empty() && extract_frame(&t.remote_video, &t.cache, true).await
}

/// 用截帧替换官方封面之前，把原封面留一份底；再让目录清单缓存失效（字节数要跟着变）。
async fn replace_cover(app: &App, t: &Target, cover: &Path, data: &[u8]) {
    if read_nonempty(cover).is_some() {
        let bak = t.cache.with_file_name(format!(
            "{}.cover.bak",
            t.cache.file_stem().unwrap_or_default().to_string_lossy()
        ));
        if read_nonempty(&bak).is_none() && std::fs::copy(cover, &bak).is_err() {
            util::log("备份原视频封面失败");
        }
        let _ = util::write_atomic(cover, data);
        if let Some(dir) = cover.parent() {
            app.store.read().await.invalidate(dir);
        }
    }
}

fn image_response(bytes: Vec<u8>) -> Response {
    (
        StatusCode::OK,
        [
            ("content-type", content_type(&bytes)),
            ("cache-control", "public, max-age=604800"),
        ],
        bytes,
    )
        .into_response()
}

/// Web 端的入口：把 [`load`] 的结果翻成 HTTP 响应。
pub async fn get(app: &App, id: &str, idx: usize, force: bool, want_frame: bool) -> Response {
    if want_frame && !frame_available() {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "缺少截帧能力（桌面需要 ffmpeg，Android 需要抽帧桥）",
        )
            .into_response();
    }
    match load(app, id, idx, force, want_frame).await {
        Some(t) => image_response(t.bytes),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Media;
    use std::fs;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xpm-thumb-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn media(kind: &str, ext: &str, thumb: &str) -> Media {
        Media {
            kind: kind.into(),
            best: format!("https://pbs.twimg.com/{kind}/{ext}.{ext}"),
            ext: ext.into(),
            w: 100,
            h: 50,
            bitrate: 0,
            thumb: thumb.into(),
        }
    }

    fn post(media: Vec<Media>) -> Post {
        Post {
            id: "100".into(),
            sn: "alice".into(),
            name: "A".into(),
            text: "t".into(),
            iso: "2026-11-02T00:00:00Z".into(),
            date: "2026-11-02".into(),
            fav: 0,
            rt: 0,
            reply: 0,
            views: 0,
            media,
            imported_at: String::new(),
            gone: false,
        }
    }

    #[test]
    fn sniffs_image_type_by_magic_bytes() {
        assert_eq!(content_type(&[0xFF, 0xD8, 0xFF, 0xE0]), "image/jpeg");
        assert_eq!(content_type(b"\x89PNG\r\n\x1a\nrest"), "image/png");
        assert_eq!(content_type(b"GIF89a____"), "image/gif");
        assert_eq!(content_type(b"RIFF0000WEBPVP8 "), "image/webp");
        assert_eq!(content_type(b"not-an-image"), "image/jpeg");
    }

    #[test]
    fn downloaded_photo_wins_over_official_url() {
        let root = temp_root("local");
        let p = post(vec![media("photo", "jpg", "")]);
        let dir = root.join("alice").join("status");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("100_01.jpg"), b"LOCAL").unwrap();
        let (s, _) = Store::open(root);
        let t = target_for(&s, &p, 0).unwrap();
        assert_eq!(t.local.first().map(|(_, s)| *s), Some(Source::Local));
        assert_eq!(read_local(&t.local).unwrap().bytes, b"LOCAL");
    }

    #[test]
    fn video_without_cover_falls_back_to_sibling_image() {
        let root = temp_root("sibling");
        let p = post(vec![
            media("photo", "jpg", ""),
            media("video", "mp4", ""),
        ]);
        let dir = root.join("alice").join("status");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("100_01.jpg"), b"PHOTO").unwrap();
        let (s, _) = Store::open(root);
        let t = target_for(&s, &p, 1).unwrap();
        // 视频自己没文件、没封面，只能取同帖那张图
        assert_eq!(t.local.first().map(|(_, src)| *src), Some(Source::Sibling));
        assert!(t.official.is_empty(), "视频没有官方封面时不该拼出官方直链");
    }

    #[test]
    fn missing_media_is_none_not_panic() {
        let root = temp_root("range");
        let p = post(vec![media("photo", "jpg", "")]);
        let (s, _) = Store::open(root);
        assert!(target_for(&s, &p, 3).is_none());
        assert!(target_for(&s, &p, 0).unwrap().local.is_empty());
    }
}
