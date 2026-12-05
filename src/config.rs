//! 配置与存档目录：`xpm-config.json`（exe 同目录）记录存档路径和上次成功的 Likes 请求模板。
//!
//! 令牌（auth_token / ct0）永远不落盘，只存在于一次抓取任务的内存里。

use crate::util;
use crate::xapi::Spec;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Config {
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub gql_path: String,
    #[serde(default)]
    pub gql_variables: String,
    #[serde(default)]
    pub gql_features: String,
}

fn config_path() -> PathBuf {
    util::exe_dir().join("xpm-config.json")
}

/// 读配置；文件不存在或写坏了都退回默认值（坏文件不覆盖，留给用户自己看）。
pub fn load() -> Config {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Config>(&t).ok())
        .unwrap_or_default()
}

/// 读 → 改 → 原子写回。返回写盘后的配置。
pub fn update(f: impl FnOnce(&mut Config)) -> Config {
    let mut cfg = load();
    f(&mut cfg);
    if let Ok(text) = serde_json::to_string_pretty(&cfg) {
        if let Err(e) = util::write_atomic(&config_path(), text.as_bytes()) {
            util::log(&format!("写配置失败：{e}"));
        }
    }
    cfg
}

/// 把用户输入的路径规范成绝对路径（`F://x-likes` → `F:\x-likes`），分隔符统一。
pub fn normalize(path: &str) -> PathBuf {
    let raw = Path::new(path);
    let abs = match std::path::absolute(raw) {
        Ok(p) => p,
        Err(_) => raw.to_path_buf(),
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        out.push(c.as_os_str());
    }
    out
}

/// 运行时覆盖的存档目录。Android 上 exe 旁不可写，必须由宿主指到应用私有目录；
/// 桌面端不用它，行为与以前一致。
static RUNTIME_ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// 只在本次进程内生效，不写配置文件（Android 上没有可写的 exe 目录）。
pub fn set_runtime_root(path: PathBuf) {
    let normalized = normalize(&path.to_string_lossy());
    let _ = RUNTIME_ROOT.set(normalized);
}

/// 存档目录的优先级：运行时覆盖 → 环境变量 `XPM_ROOT` → 配置文件 → exe 旁的 `x-likes`。
pub fn root() -> PathBuf {
    if let Some(p) = RUNTIME_ROOT.get() {
        return p.clone();
    }
    let cfg = load();
    let raw = std::env::var("XPM_ROOT")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| Some(cfg.root).filter(|s| !s.trim().is_empty()));
    match raw {
        Some(s) => normalize(&s),
        None => util::exe_dir().join("x-likes"),
    }
}

pub fn set_root(path: &Path) {
    let normalized = normalize(&path.to_string_lossy());
    update(|cfg| cfg.root = normalized.to_string_lossy().to_string());
}

/// 上次抓取成功时缓存的请求模板（不含令牌），供「只贴 Cookie」模式复用。
pub fn cached_spec() -> Option<Spec> {
    let cfg = load();
    if cfg.gql_features.is_empty() || cfg.gql_path.is_empty() || cfg.gql_variables.is_empty() {
        return None;
    }
    Some(Spec {
        base: "https://x.com".into(),
        path: cfg.gql_path,
        variables: cfg.gql_variables,
        features: cfg.gql_features,
        auth_token: String::new(),
        ct0: String::new(),
    })
}

/// 抓取成功后才调用：只存 queryId / variables / features。
pub fn save_spec(spec: &Spec) {
    update(|cfg| {
        cfg.gql_path = spec.path.clone();
        cfg.gql_variables = spec.variables.clone();
        cfg.gql_features = spec.features.clone();
    });
}

/// 浏览器默认下载目录（候选 JSON 文件从这里找）。
pub fn downloads_dir() -> PathBuf {
    if let Some(p) = dirs::download_dir() {
        if p.is_dir() {
            return p;
        }
    }
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    for name in ["Downloads", "下载"] {
        let p = home.join(name);
        if p.is_dir() {
            return p;
        }
    }
    home.join("Downloads")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_tolerates_missing_and_partial_fields() {
        let cfg: Config = serde_json::from_str(r#"{"root":"F://x-likes"}"#).unwrap();
        assert_eq!(cfg.root, "F://x-likes");
        assert!(cfg.gql_path.is_empty());
        let cfg: Config = serde_json::from_str("not json").unwrap_or_default();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn normalize_collapses_separators() {
        let p = normalize("F://x-likes");
        let s = p.to_string_lossy().replace('\\', "/");
        assert_eq!(s, "F:/x-likes");
        assert!(p.is_absolute());
        assert!(normalize("F://a//b").to_string_lossy().replace('\\', "/").ends_with("a/b"));
    }

    #[test]
    fn spec_roundtrip_keeps_tokens_out() {
        let dir = std::env::temp_dir().join(format!("xpm-cfg-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("xpm-config.json");
        util::write_atomic(&file, br#"{"gql_path":"/i/api/graphql/Q/Likes","gql_variables":"{\"userId\":\"1\"}","gql_features":"{\"a\":true}"}"#).unwrap();
        let cfg: Config = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        let spec = crate::xapi::Spec {
            base: String::new(),
            path: cfg.gql_path,
            variables: cfg.gql_variables,
            features: cfg.gql_features,
            auth_token: "SECRET".into(),
            ct0: "SECRET2".into(),
        };
        // save_spec 写的是 exe 旁的真实配置，测试里不能碰；这里只验证「序列化配置不含令牌字段」
        let text = serde_json::to_string(&Config {
            root: String::new(),
            gql_path: spec.path,
            gql_variables: spec.variables,
            gql_features: spec.features,
        })
        .unwrap();
        assert!(!text.contains("SECRET"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
