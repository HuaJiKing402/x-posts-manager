#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

//! Web 版入口：把 `xarch` 核心库包在 axum 后面，用浏览器当界面。
//!
//! 桌面原生版是独立 crate `../x-archive-native`，两者共用同一个核心库。
//! 这里只负责「起服务、单实例、打开浏览器」，不含业务规则。

mod api;

use serde_json::json;
use std::path::PathBuf;
use xarch::{config, util, App};

/// 单实例锁用的本机端口。它只用来判断「有没有别的实例在跑」，不传任何数据。
const LOCK_PORT: u16 = 47831;

fn instance_file() -> PathBuf {
    util::exe_dir().join("xpm-instance.json")
}

/// 程序没有窗口，用户没法「关掉再开」；重复双击时直接把已运行的那个实例打开，而不是再起一个
/// 去抢同一份 posts.json。返回 true 表示已转发、本进程应当退出。
async fn forward_to_running(open: bool) -> bool {
    let url = std::fs::read_to_string(instance_file())
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["url"].as_str().map(str::to_string));
    let Some(url) = url else {
        return false;
    };
    let alive = xarch::build_client()
        .get(format!("{url}/api/health"))
        .timeout(std::time::Duration::from_millis(1500))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    if !alive {
        return false;
    }
    util::log(&format!("已有实例在运行（{url}），转发后退出"));
    if open {
        util::open_browser(&url);
    }
    true
}

#[tokio::main]
async fn main() {
    let open = !std::env::args().any(|a| a == "--no-open") && std::env::var("XPM_NOOPEN").is_err();

    // 单实例：先抢本机端口锁；抢不到就看看是不是自己的另一个实例
    let _lock = tokio::net::TcpListener::bind(("127.0.0.1", LOCK_PORT)).await.ok();
    if _lock.is_none() && forward_to_running(open).await {
        return;
    }

    std::panic::set_hook(Box::new(|info| {
        util::log(&format!("panic: {info}"));
    }));

    let (app, _warning) = App::open(config::root());
    let url = match serve(app.clone(), open).await {
        Ok(url) => url,
        Err(e) => {
            util::log(&format!("启动失败：{e}"));
            return;
        }
    };
    util::log(&format!(
        "启动 root={} url={url}",
        app.store.read().await.root.display()
    ));
}

/// 绑定本机随机端口并开始服务。只有 HTTP 服务起来之后才写实例文件，
/// 这样实例文件里的地址一定可用。
async fn serve(app: std::sync::Arc<App>, open: bool) -> Result<String, std::io::Error> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let url = format!("http://127.0.0.1:{}", addr.port());
    println!("打开界面：{url}");
    let instance = json!({
        "url": url,
        "pid": std::process::id(),
        "started": util::now_stamp(),
    });
    let _ = util::write_atomic(&instance_file(), instance.to_string().as_bytes());
    if open {
        util::open_browser(&url);
    }
    axum::serve(listener, api::router(app)).await?;
    Ok(url)
}
