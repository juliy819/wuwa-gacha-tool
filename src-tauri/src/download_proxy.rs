//! GitHub 下载代理的统一定义。
//!
//! 资源包、应用更新安装包和 OCR 组件都从 GitHub Release 下载，国内直连基本不可用。
//! 三者原先各自维护一份代理列表，顺序和回退行为会逐渐漂移；这里收拢成一份：
//! 用户没选代理时按预置顺序尝试，选了代理则优先用它，失败后仍回退到其余预置源。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

use tauri::State;

use crate::AppState;

/// 预置代理前缀，按实测可用性排列。用户未指定代理时按这个顺序回退。
const PRESET_PROXIES: &[(&str, &str)] = &[
    ("gh-proxy.com", "https://gh-proxy.com"),
    ("cdn.gh-proxy.org", "https://cdn.gh-proxy.org"),
    ("hk.gh-proxy.org", "https://hk.gh-proxy.org"),
    ("ghproxy.net", "https://ghproxy.net"),
    ("cors.isteed.cc", "https://cors.isteed.cc"),
    ("edgeone.gh-proxy.org", "https://edgeone.gh-proxy.org"),
];

/// cors.isteed.cc 的拼接规则是“去掉原始协议”，其余代理都直接前缀拼接。
const ISTEED_PREFIX: &str = "https://cors.isteed.cc";
const OFFICIAL_LABEL: &str = "GitHub 官方";

static PREFERRED_PROXY: RwLock<Option<String>> = RwLock::new(None);

/// 代理偏好的版本号。下载任务在开始时记下它，中途发现变了就立刻停手重来，
/// 这样下载中切换代理不需要等当前慢速源把整包下完。
static PROXY_GENERATION: AtomicU64 = AtomicU64::new(0);

/// 下载任务发现代理被切换时的返回标记，调用方据此“重新开始”而不是报错。
pub const SWITCHED: &str = "__download_proxy_switched__";

pub fn generation() -> u64 {
    PROXY_GENERATION.load(Ordering::Relaxed)
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct PersistedPreference {
    #[serde(default)]
    proxy: Option<String>,
}

#[derive(serde::Serialize)]
pub struct DownloadProxyPreset {
    pub name: String,
    pub url: String,
}

#[derive(serde::Serialize)]
pub struct DownloadProxySettings {
    /// 当前首选代理；`None` 表示按预置顺序自动选择。
    pub proxy: Option<String>,
    pub presets: Vec<DownloadProxyPreset>,
}

fn settings_payload() -> DownloadProxySettings {
    DownloadProxySettings {
        proxy: preferred(),
        presets: PRESET_PROXIES
            .iter()
            .map(|(name, prefix)| DownloadProxyPreset {
                name: (*name).to_string(),
                url: (*prefix).to_string(),
            })
            .collect(),
    }
}

pub fn preferred() -> Option<String> {
    PREFERRED_PROXY.read().ok().and_then(|value| value.clone())
}

fn store_preferred(value: Option<String>) {
    if let Ok(mut slot) = PREFERRED_PROXY.write() {
        *slot = value;
    }
}

/// 校验并规范化用户输入。空值表示“按预置顺序自动选择”。
pub fn normalize(value: Option<&str>) -> Result<Option<String>, String> {
    let trimmed = value.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| "代理地址格式无效".to_string())?;
    if parsed.scheme() != "https" {
        return Err("代理地址必须使用 https".to_string());
    }
    if parsed.host_str().is_none() {
        return Err("代理地址缺少域名".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("代理地址不能包含查询参数或锚点".to_string());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("代理地址不能包含账号信息".to_string());
    }
    Ok(Some(trimmed.trim_end_matches('/').to_string()))
}

/// 启动时读取上次保存的首选代理；文件缺失或内容失效都退回自动顺序。
pub fn load_preference(dir: &Path) {
    let Ok(bytes) = std::fs::read(dir.join(crate::paths::DOWNLOAD_PROXY_FILENAME)) else {
        return;
    };
    let value = serde_json::from_slice::<PersistedPreference>(&bytes)
        .ok()
        .and_then(|persisted| persisted.proxy);
    match normalize(value.as_deref()) {
        Ok(proxy) => store_preferred(proxy),
        Err(error) => log::warn!(
            target: "app::download_proxy",
            "event=preference_ignored error={error}"
        ),
    }
}

fn save_preference(dir: &Path, proxy: Option<&str>) -> Result<(), String> {
    let payload = serde_json::to_vec_pretty(&PersistedPreference {
        proxy: proxy.map(str::to_string),
    })
    .map_err(|error| format!("序列化下载代理设置失败: {error}"))?;
    std::fs::create_dir_all(dir).map_err(|error| format!("创建设置目录失败: {error}"))?;
    std::fs::write(dir.join(crate::paths::DOWNLOAD_PROXY_FILENAME), payload)
        .map_err(|error| format!("保存下载代理设置失败: {error}"))
}

/// 按“首选代理 → 其余预置 → GitHub 官方”的顺序生成下载源。
pub fn sources(url: &str) -> Vec<(String, String)> {
    build_sources(preferred().as_deref(), url)
}

fn build_sources(preferred: Option<&str>, url: &str) -> Vec<(String, String)> {
    if !url.starts_with("https://github.com/") {
        return vec![("原始地址".to_string(), url.to_string())];
    }
    let mut sources = Vec::with_capacity(PRESET_PROXIES.len() + 2);
    if let Some(prefix) = preferred {
        sources.push((proxy_label(prefix), join(prefix, url)));
    }
    for (name, prefix) in PRESET_PROXIES {
        if preferred == Some(*prefix) {
            continue;
        }
        sources.push(((*name).to_string(), join(prefix, url)));
    }
    sources.push((OFFICIAL_LABEL.to_string(), url.to_string()));
    sources
}

fn join(prefix: &str, url: &str) -> String {
    if prefix == ISTEED_PREFIX {
        format!(
            "{prefix}/{}",
            url.trim_start_matches("https://")
                .trim_start_matches("http://")
        )
    } else {
        format!("{prefix}/{url}")
    }
}

fn proxy_label(prefix: &str) -> String {
    PRESET_PROXIES
        .iter()
        .find(|(_, preset)| *preset == prefix)
        .map(|(name, _)| (*name).to_string())
        .or_else(|| {
            url::Url::parse(prefix)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_string))
        })
        .unwrap_or_else(|| prefix.to_string())
}

#[tauri::command]
pub fn get_download_proxy() -> DownloadProxySettings {
    settings_payload()
}

#[tauri::command]
pub fn set_download_proxy(
    state: State<'_, AppState>,
    proxy: Option<String>,
) -> Result<DownloadProxySettings, String> {
    let normalized = normalize(proxy.as_deref())?;
    let changed = normalized.as_deref() != preferred().as_deref();
    save_preference(&state.app_data_dir, normalized.as_deref())?;
    store_preferred(normalized);
    if changed {
        // 让正在跑的下载任务在下一次检查时放弃旧代理，改用新偏好重来。
        PROXY_GENERATION.fetch_add(1, Ordering::Relaxed);
    }
    log::info!(
        target: "app::download_proxy",
        "event=preference_updated custom={} changed={changed}",
        preferred().is_some()
    );
    Ok(settings_payload())
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPSTREAM: &str = "https://github.com/example/repo/releases/download/v1/app.exe";

    #[test]
    fn auto_order_starts_with_gh_proxy_com_and_ends_with_official() {
        let sources = build_sources(None, UPSTREAM);
        let names: Vec<_> = sources.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "gh-proxy.com",
                "cdn.gh-proxy.org",
                "hk.gh-proxy.org",
                "ghproxy.net",
                "cors.isteed.cc",
                "edgeone.gh-proxy.org",
                "GitHub 官方",
            ]
        );
        assert_eq!(sources[0].1, format!("https://gh-proxy.com/{UPSTREAM}"));
        assert_eq!(
            sources[4].1,
            "https://cors.isteed.cc/github.com/example/repo/releases/download/v1/app.exe"
        );
        assert_eq!(sources.last().unwrap().1, UPSTREAM);
    }

    #[test]
    fn specified_preset_goes_first_then_falls_back_to_the_rest() {
        let sources = build_sources(Some("https://ghproxy.net"), UPSTREAM);
        assert_eq!(sources[0].0, "ghproxy.net");
        assert_eq!(sources[0].1, format!("https://ghproxy.net/{UPSTREAM}"));
        // 首选代理不重复出现，其余预置仍是完整兜底。
        assert_eq!(
            sources
                .iter()
                .filter(|(name, _)| name == "ghproxy.net")
                .count(),
            1
        );
        assert!(sources.iter().any(|(name, _)| name == "gh-proxy.com"));
        assert_eq!(sources.len(), PRESET_PROXIES.len() + 1);
    }

    #[test]
    fn custom_proxy_is_prefixed_with_the_original_github_url() {
        let sources = build_sources(Some("https://mirror.example.com"), UPSTREAM);
        assert_eq!(sources[0].0, "mirror.example.com");
        assert_eq!(
            sources[0].1,
            format!("https://mirror.example.com/{UPSTREAM}")
        );
        assert_eq!(sources.len(), PRESET_PROXIES.len() + 2);
    }

    #[test]
    fn non_github_urls_are_used_as_is() {
        let sources = build_sources(Some("https://gh-proxy.com"), "https://example.com/file.zip");
        assert_eq!(
            sources,
            vec![(
                "原始地址".to_string(),
                "https://example.com/file.zip".to_string()
            )]
        );
    }

    #[test]
    fn normalizes_user_input() {
        assert_eq!(normalize(None).unwrap(), None);
        assert_eq!(normalize(Some("   ")).unwrap(), None);
        assert_eq!(
            normalize(Some(" https://gh-proxy.com/ ")).unwrap(),
            Some("https://gh-proxy.com".to_string())
        );
        assert!(normalize(Some("http://gh-proxy.com")).is_err());
        assert!(normalize(Some("gh-proxy.com")).is_err());
        assert!(normalize(Some("https://gh-proxy.com/?a=1")).is_err());
    }
}
