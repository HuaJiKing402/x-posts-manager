use crate::store::Store;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::sync::{RwLock, Semaphore};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";

#[derive(Clone, Serialize, Default)]
pub struct Job {
    pub post_id: String,
    pub status: String,
    pub total: usize,
    pub done: usize,
    pub bytes: u64,
    pub error: String,
}

#[derive(Default)]
pub struct Jobs {
    pub items: std::sync::Mutex<HashMap<String, Job>>,
}

impl Jobs {
    pub fn set(&self, job: Job) {
        if let Ok(mut m) = self.items.lock() {
            m.insert(job.post_id.clone(), job);
        }
    }

    #[allow(dead_code)]
    pub fn get(&self, id: &str) -> Option<Job> {
        self.items.lock().ok().and_then(|m| m.get(id).cloned())
    }

    pub fn snapshot(&self) -> Vec<Job> {
        self.items
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn is_busy(&self) -> bool {
        self.snapshot()
            .iter()
            .any(|j| j.status == "queued" || j.status == "running")
    }
}

fn bump(jobs: &Arc<Jobs>, id: &str, f: impl FnOnce(&mut Job)) {
    if let Ok(mut m) = jobs.items.lock() {
        if let Some(j) = m.get_mut(id) {
            f(j);
        }
    }
}

pub async fn start(
    store: Arc<RwLock<Store>>,
    jobs: Arc<Jobs>,
    client: reqwest::Client,
    ids: Vec<String>,
) {
    for id in ids {
        let (post, dir, names, md) = {
            let s = store.read().await;
            let Some(p) = s.posts.iter().find(|p| p.id == id).cloned() else {
                continue;
            };
            (p.clone(), s.post_dir(&p), s.names(&p), s.md_body(&p))
        };

        jobs.set(Job {
            post_id: id.clone(),
            status: "queued".into(),
            total: post.media.len(),
            ..Default::default()
        });

        let jobs = jobs.clone();
        let client = client.clone();
        let sem = Arc::new(Semaphore::new(4));
        tokio::spawn(async move {
            bump(&jobs, &id, |j| j.status = "running".into());
            if let Err(e) = std::fs::create_dir_all(&dir) {
                bump(&jobs, &id, |j| {
                    j.status = "error".into();
                    j.error = format!("创建目录失败：{e}");
                });
                return;
            }
            let mut failed = String::new();
            for (i, name) in names.iter().enumerate() {
                let dst = dir.join(name);
                if let Ok(md) = std::fs::metadata(&dst) {
                    if md.len() > 0 {
                        bump(&jobs, &id, |j| {
                            j.done += 1;
                            j.bytes += md.len();
                        });
                        continue;
                    }
                }
                let url = post.media[i].best.clone();
                let _permit = sem.acquire().await.unwrap();
                let tmp = dst.with_extension(format!("{}.part", post.media[i].ext));
                let mut resp = match client
                    .get(&url)
                    .header("User-Agent", UA)
                    .header("Referer", "https://x.com/")
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        let mut msg = format!("下载失败：{e}");
                        let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&e);
                        while let Some(s) = cur {
                            msg.push_str(&format!(" | {s}"));
                            cur = std::error::Error::source(s);
                        }
                        failed = msg;
                        break;
                    }
                };
                if !resp.status().is_success() {
                    failed = format!("HTTP {}", resp.status());
                    break;
                }
                let mut file = match tokio::fs::File::create(&tmp).await {
                    Ok(f) => f,
                    Err(e) => {
                        failed = format!("写入失败：{e}");
                        break;
                    }
                };
                let mut ok = true;
                loop {
                    match resp.chunk().await {
                        Ok(Some(chunk)) => {
                            if file.write_all(&chunk).await.is_err() {
                                ok = false;
                                break;
                            }
                            let n = chunk.len() as u64;
                            bump(&jobs, &id, |j| j.bytes += n);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            failed = format!("传输中断：{e}");
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    let _ = std::fs::remove_file(&tmp);
                    break;
                }
                let _ = file.flush().await;
                drop(file);
                if std::fs::rename(&tmp, &dst).is_err() {
                    failed = "保存文件失败".into();
                    break;
                }
                bump(&jobs, &id, |j| j.done += 1);

                // 顺带存一张官方封面图，卡片和播放器用它做预览（失败不影响整体）
                let thumb = post.media[i].thumb.clone();
                if !thumb.is_empty() {
                    let tpath = dir.join(format!("{}_{:02}_thumb.jpg", id, i + 1));
                    let missing = std::fs::metadata(&tpath).map(|m| m.len() == 0).unwrap_or(true);
                    if missing {
                        if let Ok(r) = client
                            .get(&thumb)
                            .header("User-Agent", UA)
                            .header("Referer", "https://x.com/")
                            .send()
                            .await
                        {
                            if r.status().is_success() {
                                if let Ok(body) = r.bytes().await {
                                    let _ = std::fs::write(&tpath, &body);
                                }
                            }
                        }
                    }
                }
            }
            if failed.is_empty() {
                let _ = std::fs::write(dir.join(format!("{id}.md")), md);
                bump(&jobs, &id, |j| j.status = "done".into());
            } else {
                bump(&jobs, &id, |j| {
                    j.status = "error".into();
                    j.error = failed;
                });
            }
        });
    }
}
