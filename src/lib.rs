//! x-archive 的核心逻辑：推文模型、库索引、下载队列、抓图、配置。
//!
//! 这一层不认识 HTTP，也不认识任何窗口系统：
//! - 本 crate 的 bin（`src/main.rs`）是 Web 版，把它包在 axum 后面；
//! - 独立 crate `x-archive-native` 是桌面原生版，直接驱动它。
//!
//! 改业务规则请只改这里，两个前端都不该出现业务判断。

pub mod config;
pub mod model;
pub mod queue;
pub mod store;
pub mod thumb;
pub mod util;
pub mod archive;
pub mod xapi;

/// Android 专属：通过 JNI 调系统 `MediaMetadataRetriever` 抽帧，替代外部 ffmpeg。
#[cfg(target_os = "android")]
pub mod android_thumb;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use store::Store;
use tokio::sync::{RwLock, Semaphore};

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36";

/// 两个前端共用的运行时状态。字段都是线程安全的句柄，克隆 `Arc<App>` 即可共享。
pub struct App {
    pub store: Arc<RwLock<Store>>,
    pub queue: Arc<queue::Queue>,
    pub client: reqwest::Client,
    pub downloads: PathBuf,
    pub sync: Arc<Mutex<xapi::Sync>>,
    /// 预览图的外网请求并发上限
    pub thumb_sem: Arc<Semaphore>,
}

impl App {
    /// 按当前配置打开存档目录并装配运行时。
    ///
    /// 返回的 `warning` 是索引损坏之类的告警，调用方决定怎么展示（日志 / 界面）。
    pub fn open(root: PathBuf) -> (Arc<App>, Option<String>) {
        if let Err(e) = std::fs::create_dir_all(&root) {
            util::log(&format!("无法创建存档目录 {}：{e}", root.display()));
        }
        let (store, warning) = Store::open(root);
        if let Some(w) = &warning {
            util::log(w);
        }
        let client = build_client();
        let store = Arc::new(RwLock::new(store));
        let app = Arc::new(App {
            queue: queue::Queue::spawn(store.clone(), client.clone()),
            store,
            client,
            downloads: config::downloads_dir(),
            sync: Arc::new(Mutex::new(xapi::Sync::default())),
            thumb_sem: Arc::new(Semaphore::new(6)),
        });
        (app, warning)
    }
}

/// 访问外网的 HTTP 客户端。
///
/// 旧实现给了一个 600 秒的「总超时」：一个几百 MB 的视频在慢网络下必然下不完，
/// 而且每次都是下到一半被掐掉。改成只限制「建立连接」和「两次收到数据之间的间隔」：
/// 连接卡死会被发现，正常的大文件传输不会被打断。
pub fn build_client() -> reqwest::Client {
    // Android 上 reqwest 用的是「不绑定 provider」的 rustls 版本，
    // 必须先装一个默认 provider（ring），否则第一次 TLS 握手会 panic。
    #[cfg(target_os = "android")]
    {
        use std::sync::Once;
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // ring provider 被标了 deprecated（不支持后量子算法），但它是唯一
            // 不依赖 cmake/aws-lc 的纯 Rust 后端；Android 交叉编译只能用它。
            #[allow(deprecated)]
            let installed = rustls::crypto::ring::default_provider().install_default();
            if installed.is_err()
            {
                util::log("TLS provider 已被其他组件安装，沿用现有配置");
            }
        });
    }
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(90))
        .user_agent(UA);

    // Android：自带 Mozilla 根证书，自己造 rustls 配置交给 reqwest。
    //
    // 不能用默认路径：reqwest 0.13 的 rustls 后端强绑 `rustls-platform-verifier`，
    // 它在 Android 上要先拿 JavaVM + Activity 做初始化，没初始化就 panic
    // （"Expect rustls-platform-verifier to be initialized"），而 release 是
    // `panic = "abort"`，整个进程直接退——表现就是列表快速下滑时闪退。
    // 我们自己装根证书既不依赖 JNI，也不受机型/系统根证书库差异影响。
    #[cfg(target_os = "android")]
    {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        builder = builder.use_preconfigured_tls(tls);
    }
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
