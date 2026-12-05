//! 进程与文件系统的小工具：日志、原子写入、重命名重试、无窗口子进程、ffmpeg 探测、打开浏览器/目录。
//!
//! 这些都不依赖业务状态，store / queue / thumb / api 共用。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

/// exe 所在目录（配置、日志、实例文件都放这里）
pub fn exe_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."))
    })
    .clone()
}

pub fn log(msg: &str) {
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

pub fn now_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 重命名失败时重试的等待序列（毫秒）。
/// Windows 上刚写完的大文件常被杀毒软件/索引器短暂占用，rename 会报「共享冲突」，
/// 这类错误等一下就好，不该让几百 MB 的下载白费。
const RENAME_DELAYS_MS: [u64; 9] = [40, 80, 160, 320, 500, 500, 500, 500, 500];

/// 同步版：只给本来就是同步的代码用（Store::save）。
pub fn rename_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut last: Option<io::Error> = None;
    for delay in RENAME_DELAYS_MS {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(delay));
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("重命名失败")))
}

/// 异步版：等待时不占住运行时线程。
pub async fn rename_retry_async(from: &Path, to: &Path) -> io::Result<()> {
    let mut last: Option<io::Error> = None;
    for delay in RENAME_DELAYS_MS {
        let from = from.to_path_buf();
        let to = to.to_path_buf();
        match tokio::task::spawn_blocking(move || std::fs::rename(&from, &to)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
                last = Some(e);
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Ok(Err(e)) => return Err(e),
            Err(e) => return Err(io::Error::other(e)),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("重命名失败")))
}

/// 先写临时文件再重命名，任何时刻磁盘上都不会出现「写了一半」的目标文件。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file_name = path.file_name().map(|s| s.to_os_string()).unwrap_or_default();
    let mut tmp_name = file_name.clone();
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    std::fs::write(&tmp, bytes)?;
    match rename_retry(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// 把 reqwest 的错误连同底层原因拼成一句话（单独的 `e.to_string()` 经常只有 "error sending request"）
pub fn describe(e: &reqwest::Error) -> String {
    let mut msg = e.to_string();
    let mut cur = std::error::Error::source(e);
    while let Some(s) = cur {
        msg.push_str(&format!(" | {s}"));
        cur = std::error::Error::source(s);
    }
    msg.replace('\n', " ")
}

/// Windows 上 CREATE_NO_WINDOW：GUI 程序里起控制台子进程会闪一下黑框，加上这个就不闪了
#[cfg(target_os = "windows")]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(target_os = "windows")]
pub fn quiet(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

#[cfg(not(target_os = "windows"))]
pub fn quiet(cmd: &mut std::process::Command) -> &mut std::process::Command {
    cmd
}

/// 找 ffmpeg：环境变量 `XPM_FFMPEG` → exe 同目录 → 系统 PATH。
/// 只做文件存在性检查，不起子进程，所以可以在异步上下文里随便调。
pub fn ffmpeg_bin() -> Option<&'static Path> {
    static CACHE: OnceLock<Option<PathBuf>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let exe_names: &[&str] = if cfg!(windows) { &["ffmpeg.exe"] } else { &["ffmpeg"] };
            let mut cands: Vec<PathBuf> = Vec::new();
            if let Ok(p) = std::env::var("XPM_FFMPEG") {
                let p = p.trim();
                if !p.is_empty() {
                    let base = PathBuf::from(p);
                    if base.is_dir() {
                        for n in exe_names {
                            cands.push(base.join(n));
                        }
                    } else {
                        cands.push(base);
                    }
                }
            }
            let dir = exe_dir();
            for rel in ["ffmpeg.exe", "ffmpeg", "bin/ffmpeg.exe", "tools/ffmpeg.exe"] {
                cands.push(dir.join(rel));
            }
            if let Some(path) = std::env::var_os("PATH") {
                for d in std::env::split_paths(&path) {
                    if d.as_os_str().is_empty() {
                        continue;
                    }
                    for n in exe_names {
                        cands.push(PathBuf::from(&d).join(n));
                    }
                }
            }
            cands.into_iter().find(|p| p.is_file())
        })
        .as_deref()
}

pub fn open_browser(url: &str) {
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

/// 在系统文件管理器里打开目录（Windows 用 explorer）。
pub fn open_folder(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = std::process::Command::new("explorer");
        cmd.arg(path);
        quiet(&mut cmd);
        let _ = cmd.spawn();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = std::process::Command::new("xdg-open").arg(path).spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_content_and_leaves_no_tmp() {
        let dir = std::env::temp_dir().join(format!("xpm-util-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("nested").join("a.json");
        write_atomic(&file, b"one").unwrap();
        write_atomic(&file, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        let left: Vec<_> = std::fs::read_dir(file.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(left, vec!["a.json".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_retry_reports_missing_source() {
        let dir = std::env::temp_dir().join(format!("xpm-util-mv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let err = rename_retry(&dir.join("nope"), &dir.join("x")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }
}
