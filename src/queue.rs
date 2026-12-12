//! 下载队列。
//!
//! 设计要点（对应旧实现的问题）：
//! - **全局有界并发**：固定 3 个 worker，各自一次处理一条帖子。旧实现给每条帖子各起一个任务、
//!   各带一个信号量，勾 500 条就是 500 个任务同时往外冲。
//! - **单文件失败不连坐**：一条帖子里有图片 403，剩下的照常下载，帖子状态记为 `partial`。
//! - **重试 + 续传**：网络错误 / 429 / 5xx 退避重试；半截的 `.part` 用 Range 接着下。
//! - **完整性校验**：下载字节数必须等于 Content-Length，否则不算完成。
//! - **可取消**：取消就是把任务状态改掉，worker 在文件之间和每个数据块之间检查。
//! - **Markdown 在下载之后生成**：旧实现在下载前就生成了，文件大小全是 0.0 MB。

use crate::model::{Media, Post};
use crate::store::Store;
use crate::util;
use serde::Serialize;
use std::collections::HashMap;
use std::fs;
use tokio::io::AsyncWriteExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";

/// 同时处理多少条帖子（每条帖子内部的文件是顺序下载的）
const WORKERS: usize = 3;
/// 单个文件最多尝试次数
const MAX_ATTEMPTS: u32 = 3;
/// 失败原因最长保留多少字符（界面提示用）
const MAX_ERROR_LEN: usize = 400;
/// 重试退避的基数（毫秒），每次翻倍；测试里调小
static BACKOFF_MS: AtomicU64 = AtomicU64::new(600);

pub const QUEUED: &str = "queued";
pub const RUNNING: &str = "running";
pub const DONE: &str = "done";
/// 部分媒体成功
pub const PARTIAL: &str = "partial";
pub const ERROR: &str = "error";
pub const CANCELLED: &str = "cancelled";

#[derive(Clone, Serialize, Debug, Default, PartialEq)]
pub struct Job {
    pub post_id: String,
    pub status: String,
    pub total: usize,
    pub done: usize,
    pub bytes: u64,
    pub error: String,
}

pub struct Queue {
    jobs: Mutex<HashMap<String, Job>>,
    tx: mpsc::UnboundedSender<String>,
}

enum Fail {
    /// 等一下再试可能就好了
    Transient(String),
    /// 链接失效、磁盘写不进去之类，重试没有意义
    Permanent(String),
    /// 服务器明确说没有这条媒体（404 / 410）：已经下架，重试无意义。
    ///
    /// 比 `Permanent` 多做一件事——把整条帖子标成「已失效」，
    /// 否则列表里永远显示「未下载」，用户点「下载未存档」会一次次去撞同一堵墙。
    ///
    /// 别把 **403** 归到这里：403 是「不让你取」（限流、节点被封、防盗链），
    /// 媒体本身往往还在。曾经按 403 判定，一次批量下载就把 35 条好好的帖子标成了失效。
    Gone(String),
    /// 用户取消了
    Cancelled,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_live(status: &str) -> bool {
    status == QUEUED || status == RUNNING
}

fn err_text(errors: &[String]) -> String {
    errors.join("；").chars().take(MAX_ERROR_LEN).collect()
}

impl Queue {
    /// 启动常驻 worker。空闲时它们只是等在通道上。
    pub fn spawn(store: Arc<RwLock<Store>>, client: reqwest::Client) -> Arc<Queue> {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let queue = Arc::new(Queue {
            jobs: Mutex::new(HashMap::new()),
            tx,
        });
        for _ in 0..WORKERS {
            let queue = queue.clone();
            let store = store.clone();
            let client = client.clone();
            let rx = rx.clone();
            tokio::spawn(async move {
                loop {
                    let id = rx.lock().await.recv().await;
                    match id {
                        Some(id) => {
                            // 取出时可能已经被取消
                            if queue.status_of(&id).as_deref() == Some(QUEUED) {
                                run_post(&queue, &store, &client, &id).await;
                            }
                        }
                        None => break,
                    }
                }
            });
        }
        queue
    }

    fn set(&self, job: Job) {
        lock(&self.jobs).insert(job.post_id.clone(), job);
    }

    fn patch(&self, id: &str, f: impl FnOnce(&mut Job)) {
        let mut jobs = lock(&self.jobs);
        if let Some(j) = jobs.get_mut(id) {
            f(j);
        }
    }

    pub fn status_of(&self, id: &str) -> Option<String> {
        lock(&self.jobs).get(id).map(|j| j.status.clone())
    }

    #[cfg(test)]
    fn job_of(&self, id: &str) -> Option<Job> {
        lock(&self.jobs).get(id).cloned()
    }

    fn done_of(&self, id: &str) -> usize {
        lock(&self.jobs).get(id).map(|j| j.done).unwrap_or(0)
    }

    /// 入队。已经在排队或下载中的帖子跳过。返回实际排进去的条数。
    pub fn enqueue(&self, ids: &[String]) -> usize {
        let mut count = 0;
        for id in ids {
            if self.status_of(id).map(|s| is_live(&s)).unwrap_or(false) {
                continue;
            }
            self.set(Job {
                post_id: id.clone(),
                status: QUEUED.into(),
                ..Default::default()
            });
            if self.tx.send(id.clone()).is_err() {
                self.patch(id, |j| {
                    j.status = ERROR.into();
                    j.error = "下载队列不可用，请重启程序".into();
                });
                continue;
            }
            count += 1;
        }
        count
    }

    /// 取消任务：`ids` 为 None 时取消全部。排队中的立即取消；下载中的在下一个数据块前停下。
    /// 返回被取消的条数。
    pub fn cancel(&self, ids: Option<&[String]>) -> usize {
        let mut jobs = lock(&self.jobs);
        jobs.iter_mut()
            .filter(|(id, j)| is_live(&j.status) && ids.map(|l| l.contains(id)).unwrap_or(true))
            .map(|(_, j)| {
                j.status = CANCELLED.into();
            })
            .count()
    }

    /// 还没 `done` 的任务（界面要展示排队中/下载中/失败原因；已完成的不用再传）
    pub fn open_jobs(&self) -> Vec<Job> {
        lock(&self.jobs).values().filter(|j| j.status != DONE).cloned().collect()
    }

    pub fn is_busy(&self) -> bool {
        self.live_count() > 0
    }

    /// 排队中 + 下载中的任务数
    fn live_count(&self) -> usize {
        lock(&self.jobs).values().filter(|j| is_live(&j.status)).count()
    }
}

struct Task {
    post: Post,
    dir: PathBuf,
    names: Vec<String>,
}

async fn run_post(queue: &Queue, store: &RwLock<Store>, client: &reqwest::Client, id: &str) {
    let task = {
        let s = store.read().await;
        s.posts.iter().find(|p| p.id == id).map(|p| Task {
            post: p.clone(),
            dir: s.post_dir(p),
            names: s.names(p),
        })
    };
    let Some(task) = task else {
        queue.set(Job {
            post_id: id.into(),
            status: ERROR.into(),
            error: "帖子不在库里".into(),
            ..Default::default()
        });
        return;
    };
    queue.patch(id, |j| {
        j.status = RUNNING.into();
        j.total = task.post.media.len();
        j.done = 0;
        j.bytes = 0;
        j.error.clear();
    });
    // 纯文字帖也走同一条路：不下载任何东西，但照样生成笔记
    if let Err(e) = tokio::fs::create_dir_all(&task.dir).await {
        queue.patch(id, |j| {
            j.status = ERROR.into();
            j.error = format!("创建目录失败：{e}");
        });
        return;
    }

    let mut failures: Vec<String> = Vec::new();
    let mut cancelled = false;
    // 任何一项媒体 404 / 410，整条帖子就算失效（同一条推文的媒体是一起下架的）
    let mut gone = false;
    let running = || queue.status_of(id).as_deref() == Some(RUNNING);
    for (i, name) in task.names.iter().enumerate() {
        if !running() {
            cancelled = true;
            break;
        }
        let dst = task.dir.join(name);
        // 这里直接问文件系统（不走缓存）：下载时刻必须以磁盘为准
        if let Ok(md) = fs::metadata(&dst) {
            if md.len() > 0 {
                queue.patch(id, |j| {
                    j.done += 1;
                    j.bytes += md.len();
                });
                continue;
            }
        }
        let media = &task.post.media[i];
        let q = queue;
        let got = fetch_file(
            client,
            &media.best,
            &dst,
            // 进度：每个数据块累加一次；任务被取消时返回 false 让下载停下来
            |n| {
                let mut jobs = lock(&q.jobs);
                match jobs.get_mut(id) {
                    Some(j) if j.status == RUNNING => {
                        j.bytes += n;
                        true
                    }
                    _ => false,
                }
            },
            |n| q.patch(id, |j| j.bytes = j.bytes.saturating_sub(n)),
        )
        .await;
        match got {
            Ok(_) => {
                queue.patch(id, |j| j.done += 1);
                save_cover(client, &task.post.media[i], &task.dir, id, i).await;
            }
            Err(Fail::Cancelled) => {
                cancelled = true;
                break;
            }
            Err(Fail::Gone(msg)) => {
                gone = true;
                failures.push(format!("媒体 {}：{msg}（已下架）", i + 1));
            }
            Err(Fail::Transient(msg)) | Err(Fail::Permanent(msg)) => {
                failures.push(format!("媒体 {}：{}", i + 1, msg));
            }
        }
    }

    // 「已失效」落库：写进 posts.json，重启后筛选还在。
    // 放在这一批媒体下完之后、生成 Markdown 之前——md 里要不要提这件事是另一回事。
    //
    // 反向也要处理：整条全部下成功时清掉旧标记。之前按 403 判定误伤过的帖子，
    // 用户重新下一次就能自己恢复，不用手工改索引。
    let all_ok = failures.is_empty() && !cancelled;
    if gone || all_ok {
        let mut s = store.write().await;
        let mut changed = false;
        if let Some(p) = s.posts.iter_mut().find(|p| p.id == id) {
            if p.gone != gone {
                p.gone = gone;
                changed = true;
            }
        }
        if changed {
            if let Err(e) = s.save() {
                failures.push(format!("记录失效状态失败：{e}"));
            }
        }
    }

    // 磁盘状态变了，清单缓存作废，再据此生成 Markdown。
    // 不论成败都写：正文里的「未下载」清单就是磁盘的真实状态，用户在 Obsidian 里能看到缺了什么。
    let md = {
        let s = store.read().await;
        s.invalidate(&task.dir);
        s.md_body(&task.post)
    };
    if let Err(e) = util::write_atomic(&task.dir.join(format!("{id}.md")), md.as_bytes()) {
        failures.push(format!("写 Markdown 失败：{e}"));
    }
    {
        let s = store.read().await;
        s.invalidate(&task.dir);
    }
    // 最后一帖收尾时顺手重建 index.md 总览（趁本任务还没结束，不会被并发的新任务插队）
    if queue.live_count() == 1 {
        store.read().await.write_index();
    }

    let status = if cancelled {
        CANCELLED
    } else if failures.is_empty() {
        DONE
    } else if queue.done_of(id) > 0 {
        PARTIAL
    } else {
        ERROR
    };
    let text = err_text(&failures);
    queue.patch(id, |j| {
        j.status = status.into();
        j.error = text.clone();
    });
}

/// 视频顺带存一张官方封面图（卡片和播放器用它做预览）。失败不影响整体。
async fn save_cover(client: &reqwest::Client, media: &Media, dir: &Path, id: &str, idx: usize) {
    if media.thumb.is_empty() {
        return;
    }
    let path = dir.join(format!("{}_{:02}_thumb.jpg", id, idx + 1));
    if fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false) {
        return;
    }
    let Ok(resp) = client
        .get(&media.thumb)
        .header("User-Agent", UA)
        .header("Referer", "https://x.com/")
        .timeout(Duration::from_secs(30))
        .send()
        .await
    else {
        return;
    };
    if !resp.status().is_success() {
        return;
    }
    if let Ok(body) = resp.bytes().await {
        if !body.is_empty() {
            let _ = util::write_atomic(&path, &body);
        }
    }
}

/// `Content-Range: bytes 100-999/1000` → 1000
fn range_total(value: &str) -> Option<u64> {
    value.rsplit('/').next()?.trim().parse().ok()
}

/// 用时间戳低位做一点抖动，避免几个 worker 同时重试（不为此引入随机数依赖）
fn jitter() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 % 250)
        .unwrap_or(0)
}

/// 下载一个文件到 `dst`。进行中的数据写在 `<dst>.part`，完成后原子落位。
async fn fetch_file(
    client: &reqwest::Client,
    url: &str,
    dst: &Path,
    mut progress: impl FnMut(u64) -> bool,
    mut rollback: impl FnMut(u64),
) -> Result<u64, Fail> {
    let mut part_name = dst.file_name().unwrap_or_default().to_os_string();
    part_name.push(".part");
    let part = dst.with_file_name(part_name);

    let mut attempt: u32 = 0;
    loop {
        attempt += 1;
        // 上次没下完的部分：让服务器从断点接着给
        let have = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let mut req = client
            .get(url)
            .header("User-Agent", UA)
            .header("Referer", "https://x.com/");
        if have > 0 {
            req = req.header("Range", format!("bytes={have}-"));
        }
        let mut attempt_bytes: u64 = 0;
        let outcome = once(req, &part, have, &mut attempt_bytes, &mut progress).await;
        if outcome.is_err() && attempt_bytes > 0 {
            // 这次尝试作废，进度条把它的字节数退回去
            rollback(attempt_bytes);
        }
        match outcome {
            Ok(n) => return Ok(n),
            Err(e @ (Fail::Permanent(_) | Fail::Gone(_) | Fail::Cancelled)) => return Err(e),
            Err(Fail::Transient(_)) if attempt < MAX_ATTEMPTS => {
                let base = BACKOFF_MS.load(Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(base * (1 << (attempt - 1)) + jitter())).await;
            }
            Err(Fail::Transient(msg)) => {
                return Err(Fail::Transient(format!("{msg}（已重试 {} 次）", attempt - 1)));
            }
        }
    }
}

async fn once(
    req: reqwest::RequestBuilder,
    part: &Path,
    have: u64,
    attempt_bytes: &mut u64,
    progress: &mut impl FnMut(u64) -> bool,
) -> Result<u64, Fail> {
    let mut resp = match req.send().await {
        Ok(r) => r,
        Err(e) => return Err(Fail::Transient(util::describe(&e))),
    };
    let status = resp.status();
    if status.as_u16() == 429 || status.is_server_error() {
        return Err(Fail::Transient(format!("HTTP {status}")));
    }
    if !status.is_success() {
        // 半截文件没有保留的价值
        let _ = fs::remove_file(part);
        // 404 / 410 才是「这条媒体不存在了」——只有它够格标成已失效
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::GONE
        {
            return Err(Fail::Gone(format!("HTTP {status}")));
        }
        // 403 是「不让你取」而不是「没有」：限流、节点被 pbs 拦、防盗链都会回 403。
        // 当成可重试的失败，帖子留在「未下载」里，用户换个时间（或换个网络）还能再下。
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(Fail::Transient(format!("HTTP {status}（节点被拒，稍后重试）")));
        }
        return Err(Fail::Permanent(format!("HTTP {status}")));
    }

    let partial = status == reqwest::StatusCode::PARTIAL_CONTENT;
    let expected: Option<u64> = if partial {
        let header = resp
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !header.starts_with(&format!("bytes {have}-")) {
            let _ = fs::remove_file(part);
            return Err(Fail::Transient("服务器返回的分段与请求不一致，从头重下".into()));
        }
        range_total(header)
    } else {
        resp.content_length()
    };
    // 服务器不支持 Range（回了 200）就从头来，把旧的半截覆盖掉
    let append = partial && have > 0;

    let std_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(append)
        .truncate(!append)
        .open(part);
    let std_file = match std_file {
        Ok(f) => f,
        Err(e) => return Err(Fail::Permanent(format!("创建文件失败：{e}"))),
    };
    let mut file = tokio::fs::File::from_std(std_file);
    let mut written: u64 = if append { have } else { 0 };

    let mut outcome: Result<(), Fail> = Ok(());
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if let Err(e) = file.write_all(&chunk).await {
                    outcome = Err(Fail::Permanent(format!("写入失败：{e}")));
                    break;
                }
                let n = chunk.len() as u64;
                written += n;
                *attempt_bytes += n;
                if !progress(n) {
                    // 任务被取消
                    outcome = Err(Fail::Cancelled);
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                outcome = Err(Fail::Transient(format!("传输中断：{}", util::describe(&e))));
                break;
            }
        }
    }
    // 句柄必须真的关掉再改名：tokio 的 File 在 drop 时是异步关闭的
    if outcome.is_ok() && file.flush().await.is_err() {
        outcome = Err(Fail::Permanent("写入失败：flush".into()));
    }
    drop(file.into_std().await);
    outcome?;

    if let Some(exp) = expected {
        if written != exp {
            if written > exp {
                let _ = fs::remove_file(part);
            }
            return Err(Fail::Transient(format!("文件不完整（{written}/{exp} 字节）")));
        }
    }
    if written == 0 {
        let _ = fs::remove_file(part);
        return Err(Fail::Permanent("服务器返回了空文件".into()));
    }
    // `<id>_01.jpg.part` → `<id>_01.jpg`
    let name = part.file_name().unwrap_or_default().to_string_lossy();
    let final_path = part.with_file_name(name.strip_suffix(".part").unwrap_or(&name));
    util::rename_retry_async(&part, &final_path).await.map_err(|e| {
        Fail::Permanent(format!("保存文件失败：{e} → {}", final_path.display()))
    })?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// 假媒体服务器：按路径给内容，支持 Range。可以指定某条路径「前 N 次返回错误码」，
    /// 或者「声明 Content-Length 但只发一半就断开」。每个请求都记进 hits 供断言。
    #[derive(Default)]
    struct Mock {
        data: Vec<(&'static str, &'static str)>,
        fail_first: Vec<(&'static str, u16, u32)>,
        cut: Vec<(&'static str, usize)>,
    }

    impl Mock {
        fn start(self) -> (String, Arc<Mutex<Vec<String>>>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(Mutex::new(Vec::new()));
            let rules = Arc::new(self);
            let seen = Arc::new(Mutex::new(HashMap::<String, u32>::new()));
            let log = hits.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(s) = stream else { break };
                    let (rules, hits, seen) = (rules.clone(), log.clone(), seen.clone());
                    std::thread::spawn(move || serve(s, rules, hits, seen));
                }
            });
            (format!("http://{addr}"), hits)
        }
    }

    fn serve(mut s: std::net::TcpStream, rules: Arc<Mock>, hits: Arc<Mutex<Vec<String>>>, seen: Arc<Mutex<HashMap<String, u32>>>) {
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut buf = [0u8; 8192];
        let n = s.read(&mut buf).unwrap_or(0);
        let text = String::from_utf8_lossy(&buf[..n]).to_string();
        let path = text.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/").to_string();
        let range = text
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("range:"))
            .map(|l| l.splitn(2, ':').nth(1).unwrap_or("").trim().to_string());
        hits.lock().unwrap().push(format!("{path}{}", range.as_deref().map(|r| format!(" [{r}]")).unwrap_or_default()));
        let nth = { let mut m = seen.lock().unwrap(); let e = m.entry(path.clone()).or_insert(0); *e += 1; *e };

        if let Some((_, code, times)) = rules.fail_first.iter().find(|(p, _, _)| *p == path) {
            if nth <= *times {
                let body = "try later";
                let resp = format!("HTTP/1.1 {code} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
                return;
            }
        }
        let data: Vec<u8> = rules.data.iter().find(|(p, _)| *p == path).map(|(_, d)| d.as_bytes().to_vec()).unwrap_or_default();
        if data.is_empty() {
            let resp = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            let _ = s.write_all(resp.as_bytes());
            return;
        }
        let (status, start, body) = match range {
            Some(r) if r.starts_with("bytes=") => {
                let st: usize = r[6..].split('-').next().unwrap_or("0").parse().unwrap_or(0);
                ("206 Partial Content", st, data[st.min(data.len())..].to_vec())
            }
            _ => ("200 OK", 0, data.clone()),
        };
        let cut = rules.cut.iter().find(|(p, _)| *p == path).map(|(_, n)| *n).unwrap_or(0);
        let declared = if cut > 0 { body.len() + cut } else { body.len() };
        let mut resp = format!("HTTP/1.1 {status}\r\ncontent-type: application/octet-stream\r\ncontent-length: {declared}\r\n");
        if status.starts_with("206") {
            resp.push_str(&format!("content-range: bytes {start}-{}/{}/{}\r\n", data.len().saturating_sub(1), data.len(), data.len()));
        }
        resp.push_str("connection: close\r\n\r\n");
        let _ = s.write_all(resp.as_bytes());
        let _ = s.write_all(&body);
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xpm-queue-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn media(base: &str, file: &str, ext: &str, thumb: &str) -> Media {
        Media {
            kind: if ext == "mp4" { "video".into() } else { "photo".into() },
            best: format!("{base}/{file}"),
            ext: ext.into(),
            w: 0,
            h: 0,
            bitrate: 0,
            thumb: if thumb.is_empty() { String::new() } else { format!("{base}/{thumb}") },
        }
    }

    fn post(id: &str, media: Vec<Media>) -> Post {
        Post {
            id: id.into(),
            sn: "someone".into(),
            name: "Someone".into(),
            text: "hello".into(),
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

    async fn setup(tag: &str, posts: Vec<Post>) -> (Arc<RwLock<Store>>, Arc<Queue>) {
        let root = temp_root(tag);
        let (mut store, _) = Store::open(root);
        for p in posts {
            store.merge(vec![p], "now");
        }
        let store = Arc::new(RwLock::new(store));
        let queue = Queue::spawn(store.clone(), reqwest::Client::new());
        (store, queue)
    }

    async fn wait_settled(queue: &Queue, id: &str) -> Job {
        for _ in 0..2000 {
            let st = queue.status_of(id).unwrap_or_default();
            if !is_live(&st) {
                return queue.job_of(id).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("任务没有结束：{id}");
    }

    async fn post_dir(store: &RwLock<Store>, id: &str) -> PathBuf {
        let s = store.read().await;
        s.post_dir(s.posts.iter().find(|p| p.id == id).unwrap())
    }

    #[tokio::test]
    async fn downloads_everything_then_writes_markdown() {
        BACKOFF_MS.store(5, Ordering::Relaxed);
        let (base, hits) = Mock {
            data: vec![("/a.jpg", "AAAA"), ("/b.mp4", "BBBBBBBB"), ("/cover.jpg", "JPEGJPEG")],
            ..Default::default()
        }
        .start();
        let id = "100";
        let (store, queue) = setup("ok", vec![post(id, vec![media(&base, "a.jpg", "jpg", ""), media(&base, "b.mp4", "mp4", "cover.jpg")])]).await;
        queue.enqueue(&[id.into()]);
        let job = wait_settled(&queue, id).await;
        assert_eq!(job.status, DONE, "{}", job.error);
        assert_eq!((job.done, job.total), (2, 2));
        assert_eq!(job.bytes, 4 + 8, "媒体字节数");
        let dir = post_dir(&store, id).await;
        assert_eq!(fs::read(dir.join("100_01.jpg")).unwrap(), b"AAAA");
        assert_eq!(fs::read(dir.join("100_02.mp4")).unwrap(), b"BBBBBBBB");
        assert_eq!(fs::read(dir.join("100_02_thumb.jpg")).unwrap(), b"JPEGJPEG");
        let md = fs::read_to_string(dir.join("100.md")).unwrap();
        assert!(md.contains("![图片 1"), "{md}");
        assert!(md.contains("- [▶ 视频 2"), "{md}");
        assert!(!md.contains("未下载"), "{md}");
        let names: Vec<String> = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert!(names.iter().all(|n| !n.contains(".part") && !n.contains(".tmp")), "{names:?}");
        assert_eq!(hits.lock().unwrap().len(), 3);
        assert!(!queue.is_busy());
        let root = dir.parent().unwrap().parent().unwrap();
        let index = fs::read_to_string(root.join("index.md")).unwrap();
        assert!(index.contains("共 1 条已存档（库中 1 条）") && index.contains("status/100|"), "下载结束后总览要重建：{index}");
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn retries_transient_server_errors() {
        BACKOFF_MS.store(5, Ordering::Relaxed);
        let (base, hits) = Mock {
            data: vec![("/flaky.mp4", "XYZ")],
            fail_first: vec![("/flaky.mp4", 503, 1)],
            ..Default::default()
        }
        .start();
        let (store, queue) = setup("retry", vec![post("1", vec![media(&base, "flaky.mp4", "mp4", "")])]).await;
        queue.enqueue(&["1".into()]);
        let job = wait_settled(&queue, "1").await;
        assert_eq!(job.status, DONE, "{}", job.error);
        assert_eq!(hits.lock().unwrap().iter().filter(|h| h.starts_with("/flaky.mp4")).count(), 2);
        let _ = fs::remove_dir_all(post_dir(&store, "1").await.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn one_dead_link_does_not_block_the_rest() {
        let (base, _) = Mock {
            data: vec![("/ok.jpg", "OKOK")],
            ..Default::default()
        }
        .start();
        let (store, queue) = setup("partial", vec![post("2", vec![media(&base, "gone.jpg", "jpg", ""), media(&base, "ok.jpg", "jpg", "")])]).await;
        queue.enqueue(&["2".into()]);
        let job = wait_settled(&queue, "2").await;
        assert_eq!(job.status, PARTIAL);
        assert_eq!(job.done, 1);
        assert!(job.error.contains("媒体 1：HTTP 404"), "{}", job.error);
        let dir = post_dir(&store, "2").await;
        assert_eq!(fs::read(dir.join("2_02.jpg")).unwrap(), b"OKOK");
        let md = fs::read_to_string(dir.join("2.md")).unwrap();
        assert!(md.contains("- 未下载：图片 1"), "{md}");
        assert!(md.contains("![图片 2"), "{md}");
        let _ = fs::remove_dir_all(dir.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn not_found_marks_the_post_as_gone() {
        // 404 / 410 = 媒体在 X 上没了：不重试，并且要把帖子标成「已失效」落进索引
        let (base, hits) = Mock {
            fail_first: vec![("/del.jpg", 404, 99)],
            ..Default::default()
        }
        .start();
        let (store, queue) =
            setup("gone", vec![post("9", vec![media(&base, "del.jpg", "jpg", "")])]).await;
        queue.enqueue(&["9".into()]);
        let job = wait_settled(&queue, "9").await;
        assert_eq!(job.status, ERROR);
        assert!(job.error.contains("404") && job.error.contains("已下架"), "{}", job.error);
        assert_eq!(hits.lock().unwrap().len(), 1, "404 不该重试");
        {
            let s = store.read().await;
            let p = s.posts.iter().find(|p| p.id == "9").unwrap();
            assert!(p.gone, "404 要把帖子标成已失效");
            let text = fs::read_to_string(s.data_dir().join("posts.json")).unwrap();
            assert!(text.contains("\"gone\": true"), "失效状态要落盘：{text}");
        }
        let _ = fs::remove_dir_all(post_dir(&store, "9").await.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn forbidden_is_retried_but_never_marks_gone() {
        // 403 是「不让你取」（限流 / 节点被拒），不是「没有」：
        // 必须照常重试，而且绝不能把帖子标成失效——这条是 35 条误判换来的。
        BACKOFF_MS.store(5, Ordering::Relaxed);
        let (base, hits) = Mock {
            fail_first: vec![("/blocked.jpg", 403, 99)],
            ..Default::default()
        }
        .start();
        let (store, queue) =
            setup("blocked", vec![post("9", vec![media(&base, "blocked.jpg", "jpg", "")])]).await;
        queue.enqueue(&["9".into()]);
        let job = wait_settled(&queue, "9").await;
        assert_eq!(job.status, ERROR);
        assert!(job.error.contains("403"), "{}", job.error);
        assert!(hits.lock().unwrap().len() > 1, "403 要重试");
        let s = store.read().await;
        let p = s.posts.iter().find(|p| p.id == "9").unwrap();
        assert!(!p.gone, "403 不能把帖子标成失效");
        drop(s);
        let _ = fs::remove_dir_all(post_dir(&store, "9").await.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn a_successful_rerun_clears_the_gone_flag() {
        // 误判过的帖子：重新下一次成功后应当自动恢复，不用手工改 posts.json
        let (base, _) = Mock {
            data: vec![("/ok.jpg", "ok")],
            ..Default::default()
        }
        .start();
        let (store, queue) =
            setup("heal", vec![post("9", vec![media(&base, "ok.jpg", "jpg", "")])]).await;
        {
            let mut s = store.write().await;
            s.posts.iter_mut().find(|p| p.id == "9").unwrap().gone = true;
            s.save().unwrap();
        }
        queue.enqueue(&["9".into()]);
        let job = wait_settled(&queue, "9").await;
        assert_eq!(job.status, DONE, "{}", job.error);
        let s = store.read().await;
        assert!(!s.posts.iter().find(|p| p.id == "9").unwrap().gone, "下成功要清掉旧标记");
        drop(s);
        let _ = fs::remove_dir_all(post_dir(&store, "9").await.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn resumes_half_downloaded_file_with_range() {
        let (base, hits) = Mock {
            data: vec![("/big.mp4", "0123456789")],
            ..Default::default()
        }
        .start();
        let (store, queue) = setup("resume", vec![post("3", vec![media(&base, "big.mp4", "mp4", "")])]).await;
        let dir = post_dir(&store, "3").await;
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("3_01.mp4.part"), b"01234").unwrap();
        queue.enqueue(&["3".into()]);
        let job = wait_settled(&queue, "3").await;
        assert_eq!(job.status, DONE, "{}", job.error);
        assert!(hits.lock().unwrap().contains(&"/big.mp4 [bytes=5-]".to_string()), "{:?}", hits.lock().unwrap());
        assert_eq!(fs::read(dir.join("3_01.mp4")).unwrap(), b"0123456789");
        assert!(!dir.join("3_01.mp4.part").exists());
        let _ = fs::remove_dir_all(dir.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn truncated_body_is_rejected_and_kept_for_resume() {
        BACKOFF_MS.store(5, Ordering::Relaxed);
        let (base, hits) = Mock {
            data: vec![("/cut.mp4", "AAAABBBB")],
            cut: vec![("/cut.mp4", 8)],
            ..Default::default()
        }
        .start();
        let (store, queue) = setup("cut", vec![post("4", vec![media(&base, "cut.mp4", "mp4", "")])]).await;
        queue.enqueue(&["4".into()]);
        let job = wait_settled(&queue, "4").await;
        assert_eq!(job.status, ERROR);
        assert!(job.error.contains("已重试 2 次"), "{}", job.error);
        let dir = post_dir(&store, "4").await;
        assert!(!dir.join("4_01.mp4").exists(), "不完整的文件不能冒充成品");
        assert!(dir.join("4_01.mp4.part").exists(), "半截文件留着下次续传");
        let h = hits.lock().unwrap();
        assert!(h[1].starts_with("/cut.mp4 [bytes=8-]"), "第二次应当带着已有长度去续传：{h:?}");
        let _ = fs::remove_dir_all(dir.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn cancelled_job_never_touches_the_network() {
        let (base, hits) = Mock {
            data: vec![("/x.jpg", "XX")],
            ..Default::default()
        }
        .start();
        let (_store, queue) = setup("cancel", vec![post("5", vec![media(&base, "x.jpg", "jpg", "")])]).await;
        assert_eq!(queue.enqueue(&["5".into()]), 1);
        assert_eq!(queue.enqueue(&["5".into()]), 0, "排队中的不重复入队");
        assert_eq!(queue.cancel(None), 1);
        assert!(!queue.is_busy());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(queue.status_of("5").as_deref(), Some(CANCELLED));
        assert!(hits.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn text_only_post_still_gets_a_note() {
        let (_store, queue) = setup("textonly", vec![post("7", vec![])]).await;
        queue.enqueue(&["7".into()]);
        let job = wait_settled(&queue, "7").await;
        assert_eq!(job.status, DONE, "{}", job.error);
        assert_eq!((job.done, job.total), (0, 0));
        let md = fs::read_to_string(post_dir(&_store, "7").await.join("7.md")).unwrap();
        assert!(md.contains("hello"), "{md}");
        let _ = fs::remove_dir_all(post_dir(&_store, "7").await.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn all_links_dead_still_writes_note_with_missing_list() {
        let (store, queue) = setup("dead", vec![post("8", vec![media("http://127.0.0.1:9/dead.jpg", "dead.jpg", "jpg", "")])]).await;
        queue.enqueue(&["8".into()]);
        let job = wait_settled(&queue, "8").await;
        assert_eq!(job.status, ERROR);
        let md = fs::read_to_string(post_dir(&store, "8").await.join("8.md")).unwrap();
        assert!(md.contains("- 未下载：图片 1"), "{md}");
        let _ = fs::remove_dir_all(post_dir(&store, "8").await.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn existing_files_are_skipped() {
        let (base, hits) = Mock {
            data: vec![("/a.jpg", "AAAA"), ("/b.jpg", "BBBB")],
            ..Default::default()
        }
        .start();
        let (store, queue) = setup("skip", vec![post("6", vec![media(&base, "a.jpg", "jpg", ""), media(&base, "b.jpg", "jpg", "")])]).await;
        let dir = post_dir(&store, "6").await;
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("6_01.jpg"), b"AAAA").unwrap();
        queue.enqueue(&["6".into()]);
        let job = wait_settled(&queue, "6").await;
        assert_eq!(job.status, DONE, "{}", job.error);
        assert_eq!(job.done, 2);
        assert_eq!(hits.lock().unwrap().as_slice(), ["/b.jpg".to_string()].as_slice());
        let _ = fs::remove_dir_all(dir.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn range_total_and_error_text() {
        assert_eq!(range_total("bytes 5-9/10"), Some(10));
        assert_eq!(range_total("bytes 5-9/*"), None);
        assert_eq!(range_total("garbage"), None);
        let long: String = std::iter::repeat_n('x', MAX_ERROR_LEN + 50).collect();
        assert_eq!(err_text(&[long]).chars().count(), MAX_ERROR_LEN);
    }
}
