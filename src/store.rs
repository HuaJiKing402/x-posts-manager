//! 库索引与磁盘布局。一个存档目录长这样：
//!
//! ```text
//! <root>/_data/posts.json        库索引（原子写入）
//! <root>/_data/import-*.json     导入的原始 JSON 备份（只在有新增时写，保留最近 20 份）
//! <root>/_data/thumbs/           预览图缓存
//! <root>/<用户名>/status/<推文ID>.md + <推文ID>_NN.ext
//! ```
//!
//! 「已下载多少」完全靠扫描磁盘得出，posts.json 里不存下载状态，
//! 所以用户手动删文件、挪文件都不会和索引打架。为了不在每次刷新时对几千个文件逐个 stat，
//! 这里按目录缓存「文件名 → 大小」清单：目录 mtime 变了或超过 TTL 就重扫，
//! 自己写过文件后也会主动失效。

use crate::model::Post;
use crate::util;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// 目录清单的最大复用时间：兜底文件系统 mtime 不可靠、或用户在资源管理器里改动的情况
const LISTING_TTL: Duration = Duration::from_secs(2);
/// 保留多少份导入备份
const KEEP_IMPORTS: usize = 20;

struct Listing {
    mtime: Option<SystemTime>,
    at: Instant,
    files: Arc<HashMap<String, u64>>,
}

pub struct Store {
    pub root: PathBuf,
    pub posts: Vec<Post>,
    listings: Mutex<HashMap<PathBuf, Listing>>,
    /// 打开目录时发现的问题（例如索引损坏），交给界面提示一次
    warning: Mutex<Option<String>>,
}

fn yaml(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Obsidian 双链里 `| # [ ] ^` 都有含义，别名里出现会把链接弄坏
fn wiki_safe(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '|' | '#' | '[' | ']' | '^' | '\n' | '\r' => ' ',
            other => other,
        })
        .take(80)
        .collect()
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // 持锁期间不会 panic；真 poisoned 了也没必要把整个应用带崩
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Store {
    /// 打开存档目录并载入索引。第二个返回值是给用户看的告警（例如索引损坏）。
    pub fn open(root: PathBuf) -> (Store, Option<String>) {
        let mut store = Store {
            root,
            posts: Vec::new(),
            listings: Mutex::new(HashMap::new()),
            warning: Mutex::new(None),
        };
        let _ = fs::create_dir_all(store.data_dir());
        let file = store.data_dir().join("posts.json");
        let mut warning = None;
        if let Ok(text) = fs::read_to_string(&file) {
            match serde_json::from_str::<Vec<Post>>(&text) {
                Ok(list) => store.posts = list,
                Err(_) if text.trim().is_empty() => {
                    // 旧版本非原子写入被打断会留下空文件，没什么可抢救的
                    warning = Some("库索引是空文件，已按空库启动；重新导入 JSON 即可恢复".to_string());
                }
                Err(e) => {
                    // 绝不能带着空库继续跑：下一次 save() 会把好数据覆盖掉
                    let bak = store
                        .data_dir()
                        .join(format!("posts.corrupt-{}.json", chrono::Local::now().format("%Y%m%d-%H%M%S")));
                    let saved = fs::rename(&file, &bak).is_ok();
                    let msg = format!(
                        "库索引解析失败（{e}），{}已按空库启动",
                        if saved {
                            format!("原文件另存为 {}，", bak.file_name().unwrap_or_default().to_string_lossy())
                        } else {
                            String::new()
                        }
                    );
                    util::log(&msg);
                    warning = Some(msg);
                }
            }
        }
        *lock(&mut store.warning) = warning.clone();
        (store, warning)
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join("_data")
    }

    /// 取走打开时的告警（只提示一次）
    pub fn take_warning(&self) -> Option<String> {
        lock(&self.warning).take()
    }

    pub fn thumbs_dir(&self) -> PathBuf {
        self.data_dir().join("thumbs")
    }

    /// 原子写入索引并重建 index.md
    pub fn save(&self) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(&self.posts).unwrap_or_else(|_| "[]".into());
        util::write_atomic(&self.data_dir().join("posts.json"), text.as_bytes())?;
        self.write_index();
        Ok(())
    }

    /// 合并新导入的帖子，返回（新增数，总数）。已存在的帖子保持原样（不改下载状态）。
    pub fn merge(&mut self, mut incoming: Vec<Post>, imported_at: &str) -> (usize, usize) {
        let mut known: HashSet<String> = self.posts.iter().map(|p| p.id.clone()).collect();
        let mut added = 0;
        for p in incoming.iter_mut() {
            if known.insert(p.id.clone()) {
                p.imported_at = imported_at.to_string();
                self.posts.push(p.clone());
                added += 1;
            }
        }
        self.posts
            .sort_by(|a, b| b.iso.cmp(&a.iso).then(b.id.cmp(&a.id)));
        (added, self.posts.len())
    }

    /// 备份这次导入的原始 JSON；只保留最近 KEEP_IMPORTS 份。
    pub fn backup_import(&self, raw: &str) {
        let dir = self.data_dir();
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        let name = format!("import-{}.json", chrono::Local::now().format("%Y%m%d-%H%M%S"));
        if let Err(e) = util::write_atomic(&dir.join(&name), raw.as_bytes()) {
            util::log(&format!("备份导入文件失败：{e}"));
            return;
        }
        let mut olds: Vec<(SystemTime, PathBuf)> = Vec::new();
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if n.starts_with("import-") && n.ends_with(".json") && n != name {
                    let t = e.metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                    olds.push((t, e.path()));
                }
            }
        }
        olds.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, path) in olds.into_iter().skip(KEEP_IMPORTS - 1) {
            let _ = fs::remove_file(path);
        }
    }

    pub fn post_dir(&self, p: &Post) -> PathBuf {
        self.root.join(&p.sn).join("status")
    }

    pub fn media_name(&self, p: &Post, idx: usize, ext: &str) -> String {
        format!("{}_{:02}.{}", p.id, idx + 1, ext)
    }

    /// 视频封面文件名（`<id>_<nn>_thumb.jpg`）
    pub fn thumb_name(&self, p: &Post, idx: usize) -> String {
        format!("{}_{:02}_thumb.jpg", p.id, idx + 1)
    }

    /// 目录清单：文件名 → 字节数。按目录缓存，见文件头说明。
    ///
    /// 热路径（TTL 之内）完全不碰文件系统：上千条帖子的整库刷新才不会退化成上千次 `stat`。
    /// 自己写盘后调用 [`invalidate`](Self::invalidate) 立即生效；外部改动（资源管理器、Obsidian）
    /// 最多晚 TTL 这么久才被看到。
    pub fn listing(&self, dir: &Path) -> Arc<HashMap<String, u64>> {
        {
            let mut cache = lock(&self.listings);
            if let Some(c) = cache.get_mut(dir) {
                if c.at.elapsed() < LISTING_TTL {
                    return c.files.clone();
                }
                // TTL 到了：目录没动过就续期，动过才重读
                let mtime = fs::metadata(dir).and_then(|m| m.modified()).ok();
                if c.mtime == mtime {
                    c.at = Instant::now();
                    return c.files.clone();
                }
            }
        }
        let mtime = fs::metadata(dir).and_then(|m| m.modified()).ok();
        let mut files = HashMap::new();
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let Ok(md) = e.metadata() else { continue };
                if md.is_file() {
                    files.insert(e.file_name().to_string_lossy().into_owned(), md.len());
                }
            }
        }
        let files = Arc::new(files);
        lock(&self.listings).insert(
            dir.to_path_buf(),
            Listing {
                mtime,
                at: Instant::now(),
                files: files.clone(),
            },
        );
        files
    }

    /// 自己往这个目录写了东西之后调用，下一次读取立即反映出来。
    pub fn invalidate(&self, dir: &Path) {
        lock(&self.listings).remove(dir);
    }

    pub fn invalidate_post(&self, p: &Post) {
        self.invalidate(&self.post_dir(p));
    }

    pub fn names(&self, p: &Post) -> Vec<String> {
        p.media
            .iter()
            .enumerate()
            .map(|(i, m)| self.media_name(p, i, &m.ext))
            .collect()
    }

    pub fn has_thumb(&self, p: &Post, idx: usize, files: &HashMap<String, u64>) -> bool {
        if p.media[idx].thumb.is_empty() {
            return false;
        }
        files.get(&self.thumb_name(p, idx)).copied().unwrap_or(0) > 0
    }

    /// 已下载的媒体数量与总字节数（含视频封面）
    pub fn downloaded(&self, p: &Post) -> (usize, u64) {
        let files = self.listing(&self.post_dir(p));
        let mut count = 0;
        let mut bytes = 0;
        for (i, name) in self.names(p).iter().enumerate() {
            if let Some(n) = files.get(name) {
                if *n > 0 {
                    count += 1;
                    bytes += *n;
                }
            }
            if !p.media[i].thumb.is_empty() {
                bytes += files.get(&self.thumb_name(p, i)).copied().unwrap_or(0);
            }
        }
        (count, bytes)
    }

    pub fn has_md(&self, p: &Post) -> bool {
        self.has_md_in(p, &self.listing(&self.post_dir(p)))
    }

    pub fn has_md_in(&self, p: &Post, files: &HashMap<String, u64>) -> bool {
        files.get(&format!("{}.md", p.id)).copied().unwrap_or(0) > 0
    }

    /// 生成这条帖子的 Obsidian 笔记。没下载到的媒体会明确标成「未下载」，而不是给一个 0 MB 的坏链接。
    pub fn md_body(&self, p: &Post) -> String {
        let url = format!("https://x.com/{}/status/{}", p.sn, p.id);
        let files = self.listing(&self.post_dir(p));
        let mut out = String::new();
        out.push_str("---\n");
        out.push_str(&format!("url: {url}\n"));
        out.push_str(&format!("author: {}\n", yaml(&p.name)));
        out.push_str(&format!("handle: {}\n", p.sn));
        out.push_str(&format!("posted: {}\n", p.iso));
        out.push_str(&format!("likes: {}\n", p.fav));
        out.push_str(&format!("retweets: {}\n", p.rt));
        out.push_str(&format!("replies: {}\n", p.reply));
        out.push_str(&format!("views: {}\n", p.views));
        out.push_str(&format!("media: {}\n", p.media.len()));
        out.push_str(&format!("saved: {}\n", chrono::Local::now().format("%Y-%m-%d")));
        out.push_str("tags:\n  - x/likes\n---\n\n");

        let title: String = p.text.lines().next().unwrap_or("").chars().take(80).collect();
        out.push_str(&format!("# {}\n\n", if title.trim().is_empty() { &p.id } else { &title }));
        out.push_str(p.text.trim());
        out.push_str("\n\n");
        out.push_str(&format!("来源：[{url}]({url})\n\n"));
        if !p.media.is_empty() {
            out.push_str("## 媒体\n\n");
            for (i, name) in self.names(p).iter().enumerate() {
                let size = files.get(name).copied().unwrap_or(0);
                if size == 0 {
                    out.push_str(&format!("- 未下载：{} {}\n", if name.ends_with(".mp4") { "视频" } else { "图片" }, i + 1));
                    continue;
                }
                let size = size as f64 / 1048576.0;
                if name.ends_with(".mp4") {
                    if self.has_thumb(p, i, &files) {
                        out.push_str(&format!("![视频封面 {}]({})\n\n", i + 1, self.thumb_name(p, i)));
                    }
                    out.push_str(&format!("- [▶ 视频 {}（{:.1} MB）]({})\n", i + 1, size, name));
                } else {
                    out.push_str(&format!("![图片 {}（{:.1} MB）]({})\n", i + 1, size, name));
                }
            }
            out.push('\n');
        }
        out
    }

    /// 删除这条帖子的本地文件：`<id>.md` 和 `<id>_*`（媒体、封面、未完成的 .part）。
    /// 必须精确匹配：只按「以 id 开头」判断会把 18 位旧 ID 和 19 位新 ID 混起来。
    pub fn remove(&self, p: &Post) -> std::io::Result<usize> {
        let dir = self.post_dir(p);
        let prefix = format!("{}_", p.id);
        let md = format!("{}.md", p.id);
        let mut removed = 0;
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name == md || name.starts_with(&prefix) {
                    if fs::remove_file(entry.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        let _ = fs::remove_dir(&dir);
        if let Some(author_dir) = dir.parent() {
            if author_dir.parent() == Some(self.root.as_path()) {
                let _ = fs::remove_dir(author_dir);
            }
        }
        self.invalidate(&dir);
        Ok(removed)
    }

    pub fn write_index(&self) {
        let mut lines = vec!["# X 点赞存档".to_string(), String::new()];
        let saved: Vec<&Post> = self.posts.iter().filter(|p| self.has_md(p)).collect();
        lines.push(format!("共 {} 条已存档（库中 {} 条）。", saved.len(), self.posts.len()));
        lines.push(String::new());
        for p in saved {
            let first: String = wiki_safe(&p.text.replace('\n', " "));
            lines.push(format!(
                "- {} · {}（@{}）— [[{}/status/{}|{}]]",
                p.date, wiki_safe(&p.name), p.sn, p.sn, p.id, first
            ));
        }
        if let Err(e) = util::write_atomic(&self.root.join("index.md"), lines.join("\n").as_bytes()) {
            util::log(&format!("写 index.md 失败：{e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xpm-store-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn post(id: &str, sn: &str, media: usize) -> Post {
        Post {
            id: id.into(),
            sn: sn.into(),
            name: "Name".into(),
            text: "first line [[bad|link]]\nsecond".into(),
            iso: "2026-11-02T00:00:00Z".into(),
            date: "2026-11-02".into(),
            fav: 1,
            rt: 2,
            reply: 3,
            views: 4,
            media: (0..media)
                .map(|i| crate::model::Media {
                    kind: if i % 2 == 0 { "photo".into() } else { "video".into() },
                    best: String::new(),
                    ext: if i % 2 == 0 { "jpg".into() } else { "mp4".into() },
                    w: 0,
                    h: 0,
                    bitrate: 0,
                    thumb: if i % 2 == 0 { String::new() } else { "https://x/t.jpg".into() },
                })
                .collect(),
            imported_at: String::new(),
            gone: false,
        }
    }

    #[test]
    fn save_and_reopen_roundtrip() {
        let root = temp_root("roundtrip");
        let (mut s, warn) = Store::open(root.clone());
        assert!(warn.is_none());
        s.merge(vec![post("1", "a", 1), post("2", "b", 2)], "now");
        s.save().unwrap();
        let (s2, _) = Store::open(root.clone());
        assert_eq!(s2.posts.len(), 2);
        assert_eq!(s2.posts[0].id, "2", "按时间倒序");
        assert!(root.join("index.md").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_index_is_preserved_not_overwritten() {
        let root = temp_root("corrupt");
        let file = root.join("_data").join("posts.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "[{\"id\": \"1\", oops").unwrap();
        let (mut s, warn) = Store::open(root.clone());
        let warn = warn.expect("应当告警");
        assert!(warn.contains("解析失败"));
        s.merge(vec![post("9", "z", 0)], "now");
        s.save().unwrap();
        let backups: Vec<_> = fs::read_dir(root.join("_data"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("posts.corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "坏文件要留底");
        let (s3, _) = Store::open(root.clone());
        assert_eq!(s3.posts.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_index_file_only_warns() {
        let root = temp_root("empty");
        fs::create_dir_all(root.join("_data")).unwrap();
        fs::write(root.join("_data").join("posts.json"), "").unwrap();
        let (s, warn) = Store::open(root.clone());
        assert!(s.posts.is_empty());
        assert!(warn.unwrap().contains("空文件"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_is_idempotent_and_keeps_existing() {
        let mut s = Store {
            root: temp_root("merge"),
            posts: Vec::new(),
            listings: Mutex::new(HashMap::new()),
            warning: Mutex::new(None),
        };
        let (a, total) = s.merge(vec![post("1", "a", 0)], "t1");
        assert_eq!((a, total), (1, 1));
        let mut again = post("1", "a", 0);
        again.name = "Renamed".into();
        let (a, total) = s.merge(vec![again, post("2", "b", 0)], "t2");
        assert_eq!((a, total), (1, 2));
        assert_eq!(s.posts.iter().find(|p| p.id == "1").unwrap().name, "Name");
        let _ = fs::remove_dir_all(&s.root);
    }

    #[test]
    fn downloaded_counts_from_disk_and_follows_invalidation() {
        let root = temp_root("listing");
        let (mut s, _) = Store::open(root.clone());
        let p = post("100", "alice", 2);
        s.merge(vec![p.clone()], "now");
        let dir = s.post_dir(&p);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(s.downloaded(&p), (0, 0));
        assert!(!s.has_md(&p));
        fs::write(dir.join("100_01.jpg"), b"abc").unwrap();
        // 写完不失效：TTL 内可能读到旧清单，这正是 invalidate 存在的原因
        s.invalidate(&dir);
        assert_eq!(s.downloaded(&p), (1, 3));
        fs::write(dir.join("100_02.mp4"), b"12345").unwrap();
        fs::write(dir.join("100_02_thumb.jpg"), b"xy").unwrap();
        fs::write(dir.join("100.md"), b"md").unwrap();
        s.invalidate(&dir);
        assert_eq!(s.downloaded(&p), (2, 10));
        assert!(s.has_md(&p));
        let body = s.md_body(&p);
        assert!(body.contains("![图片 1（0.0 MB）](100_01.jpg)"));
        assert!(body.contains("![视频封面 2](100_02_thumb.jpg)"));
        assert!(body.contains("[[bad|link]]"), "笔记正文原样保留，不做任何改写");
        s.write_index();
        let index = fs::read_to_string(root.join("index.md")).unwrap();
        // `[[`、`|`、`]]` 各被换成一个空格，换行也换成空格
        assert!(index.contains("[[alice/status/100|first line   bad link   second]]"), "{index}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn md_marks_missing_media_instead_of_fake_links() {
        let root = temp_root("md");
        let (s, _) = Store::open(root.clone());
        let p = post("7", "bob", 2);
        fs::create_dir_all(s.post_dir(&p)).unwrap();
        fs::write(s.post_dir(&p).join("7_01.jpg"), b"0123456789").unwrap();
        s.invalidate(&s.post_dir(&p));
        let body = s.md_body(&p);
        assert!(body.contains("![图片 1"));
        assert!(body.contains("- 未下载：视频 2"));
        assert!(!body.contains("视频 2（"), "没下载的媒体不能给出一个带大小的链接");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn remove_matches_exact_id_only() {
        let root = temp_root("remove");
        let (s, _) = Store::open(root.clone());
        let short = post("123", "carol", 1);
        let long = post("1234", "carol", 1);
        let dir = s.post_dir(&short);
        assert_eq!(dir, s.post_dir(&long), "同一作者的帖子在同一目录");
        fs::create_dir_all(&dir).unwrap();
        for name in ["123.md", "123_01.jpg", "123_01.jpg.part", "1234.md", "1234_01.jpg"] {
            fs::write(dir.join(name), b"data").unwrap();
        }
        let removed = s.remove(&short).unwrap();
        assert_eq!(removed, 3);
        assert!(!dir.join("123.md").exists());
        assert!(dir.join("1234.md").exists(), "前缀相同的另一条帖子不能被误删");
        assert!(dir.join("1234_01.jpg").exists());
        s.remove(&long).unwrap();
        assert!(!dir.exists(), "空目录要顺手清掉");
        assert!(!root.join("carol").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn import_backups_are_capped() {
        let root = temp_root("imports");
        let (s, _) = Store::open(root.clone());
        fs::create_dir_all(s.data_dir()).unwrap();
        // 预置 25 份旧备份（时间戳各不相同）
        for i in 0..25 {
            let name = format!("import-202001{:02}-000000.json", i + 1);
            fs::write(s.data_dir().join(name), "old").unwrap();
        }
        s.backup_import("new");
        let n = fs::read_dir(s.data_dir())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("import-"))
            .count();
        assert_eq!(n, KEEP_IMPORTS);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn index_survives_hostile_text() {
        let root = temp_root("index");
        let (mut s, _) = Store::open(root.clone());
        let mut p = post("5", "dave", 0);
        p.text = "a]]b|c".into();
        p.name = "x|y".into();
        s.merge(vec![p], "now");
        fs::create_dir_all(s.post_dir(&s.posts[0])).unwrap();
        fs::write(s.post_dir(&s.posts[0]).join("5.md"), b"md").unwrap();
        s.invalidate(&s.post_dir(&s.posts[0]));
        s.write_index();
        let index = fs::read_to_string(root.join("index.md")).unwrap();
        assert!(index.contains("[[dave/status/5|a  b c]]"), "{index}");
        assert_eq!(index.matches('|').count(), 1, "只允许双链自带的那个竖线");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn old_index_without_new_fields_still_loads() {
        // 早期 posts.json 没有 imported_at 字段，必须能继续读
        let text = json!([{
            "id": "1", "sn": "a", "name": "n", "text": "t", "iso": "2026-01-01T00:00:00Z",
            "date": "2026-01-01", "fav": 1, "rt": 1, "reply": 1, "views": 1, "media": []
        }])
        .to_string();
        let posts: Vec<Post> = serde_json::from_str(&text).unwrap();
        assert_eq!(posts[0].imported_at, "");
    }
}
