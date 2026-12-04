use crate::model::Post;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub struct Store {
    pub root: PathBuf,
    pub posts: Vec<Post>,
}

fn yaml(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        let mut store = Store {
            root,
            posts: Vec::new(),
        };
        let _ = fs::create_dir_all(store.data_dir());
        let file = store.data_dir().join("posts.json");
        if let Ok(text) = fs::read_to_string(&file) {
            if let Ok(list) = serde_json::from_str::<Vec<Post>>(&text) {
                store.posts = list;
            }
        }
        store
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.join("_data")
    }

    pub fn save(&self) {
        let _ = fs::create_dir_all(self.data_dir());
        if let Ok(text) = serde_json::to_string_pretty(&self.posts) {
            let _ = fs::write(self.data_dir().join("posts.json"), text);
        }
        self.write_index();
    }

    /// 合并新导入的帖子，返回（新增数，总数）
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

    pub fn has_thumb(&self, p: &Post, idx: usize) -> bool {
        if p.media[idx].thumb.is_empty() {
            return false;
        }
        fs::metadata(self.post_dir(p).join(self.thumb_name(p, idx)))
            .map(|m| m.len() > 0)
            .unwrap_or(false)
    }

    pub fn names(&self, p: &Post) -> Vec<String> {
        p.media
            .iter()
            .enumerate()
            .map(|(i, m)| self.media_name(p, i, &m.ext))
            .collect()
    }

    /// 已下载的媒体数量与总字节数
    pub fn downloaded(&self, p: &Post) -> (usize, u64) {
        let dir = self.post_dir(p);
        let mut count = 0;
        let mut bytes = 0;
        for (i, name) in self.names(p).iter().enumerate() {
            if let Ok(md) = fs::metadata(dir.join(name)) {
                if md.len() > 0 {
                    count += 1;
                    bytes += md.len();
                }
            }
            if self.has_thumb(p, i) {
                bytes += fs::metadata(dir.join(self.thumb_name(p, i)))
                    .map(|m| m.len())
                    .unwrap_or(0);
            }
        }
        (count, bytes)
    }

    pub fn has_md(&self, p: &Post) -> bool {
        self.post_dir(p).join(format!("{}.md", p.id)).exists()
    }

    pub fn md_body(&self, p: &Post) -> String {
        let url = format!("https://x.com/{}/status/{}", p.sn, p.id);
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

        let title = p.text.lines().next().unwrap_or("").chars().take(80).collect::<String>();
        out.push_str(&format!("# {}\n\n", if title.trim().is_empty() { &p.id } else { &title }));
        out.push_str(p.text.trim());
        out.push_str("\n\n");
        out.push_str(&format!("来源：[{url}]({url})\n\n"));
        if !p.media.is_empty() {
            out.push_str("## 媒体\n\n");
            for (i, name) in self.names(p).iter().enumerate() {
                let size = fs::metadata(self.post_dir(p).join(name))
                    .map(|m| m.len())
                    .unwrap_or(0) as f64
                    / 1048576.0;
                if name.ends_with(".mp4") {
                    if self.has_thumb(p, i) {
                        out.push_str(&format!(
                            "![视频封面 {}]({})\n\n",
                            i + 1,
                            self.thumb_name(p, i)
                        ));
                    }
                    out.push_str(&format!(
                        "- [▶ 视频 {}（{:.1} MB）]({})\n",
                        i + 1,
                        size,
                        name
                    ));
                } else {
                    out.push_str(&format!("![图片 {}（{:.1} MB）]({})\n", i + 1, size, name));
                }
            }
            out.push('\n');
        }
        out
    }

    #[allow(dead_code)]
    pub fn write_md(&self, p: &Post) -> std::io::Result<()> {
        let dir = self.post_dir(p);
        fs::create_dir_all(&dir)?;
        fs::write(dir.join(format!("{}.md", p.id)), self.md_body(p))
    }

    pub fn remove(&self, p: &Post) -> std::io::Result<()> {
        let dir = self.post_dir(p);
        let mut removed = 0;
        if let Ok(rd) = fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with(&p.id) {
                    if fs::remove_file(entry.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
        let _ = removed;
        let _ = fs::remove_dir(&dir);
        let _ = fs::remove_dir(dir.parent().unwrap_or(Path::new(".")));
        Ok(())
    }

    pub fn write_index(&self) {
        let mut lines = vec!["# X 点赞存档".to_string(), String::new()];
        let saved: Vec<&Post> = self.posts.iter().filter(|p| self.has_md(p)).collect();
        lines.push(format!("共 {} 条已存档（库中 {} 条）。", saved.len(), self.posts.len()));
        lines.push(String::new());
        for p in saved {
            let first: String = p.text.replace('\n', " ").chars().take(60).collect();
            lines.push(format!(
                "- {} · {}（@{}）— [[{}/status/{}|{}]]",
                p.date, p.name, p.sn, p.sn, p.id, first
            ));
        }
        let _ = fs::write(self.root.join("index.md"), lines.join("\n") + "\n");
    }
}
