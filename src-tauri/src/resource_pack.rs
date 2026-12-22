use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::assets::AssetCatalog;
use crate::AppState;
use tauri::State;

const RESOURCE_MANIFEST_URL: &str = "https://github.com/juliy819/wuwa-gacha-tool-resources/releases/latest/download/resource-manifest.json";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;
/// 增量包只应包含本版本变化的素材，体积远小于整包；上限留出足够余量，
/// 但一旦超过就说明清单出了问题，宁可回退整包也不按声明大小无节制下载。
const MAX_DELTA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CATALOG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PORTRAIT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 4_096;

/// 建连（含响应头）与首个数据块的探测超时：判断这个镜像**活不活**。
const SOURCE_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// 数据块之间的空闲超时：只有连续这么久收不到任何数据，才算这个源死了。
/// 这是"空闲"而不是"总时长"——资源包有 19.5MB，实测最快的镜像也只有
/// 130~400KB/s，下完需要 50~150s，绝不能用总时长去判定源的健康。
const SOURCE_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 下载速率采样窗口。按块算瞬时速率会被“一次收到一大段缓冲”放大成几百 MB/s，
/// 所以改成每累计 500ms 用“这段窗口内的字节数 / 实际耗时”算一次。
const SPEED_SAMPLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// 资源包/清单下载专用客户端。
///
/// 共享的 `state.http` 带 20s 的“整请求总截止时间”（reqwest 的 `timeout()` 是
/// 含响应体下载完的总时限，不是连接超时），19.5MB 的资源包在慢速镜像上必然
/// 下到一半就被掐断，表现为“下到一半换源，一路换到直连然后失败”。这里改成
/// 建连探活 + 数据块空闲超时，不设总时限。
fn download_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("构建资源包下载客户端失败")
    })
}

/// 从一个已知版本升级到当前版本所需的增量包。
///
/// 资源包每次发版只新增少量图标和立绘，整包 19MB 里绝大部分是上一版就有的内容。
/// 生产端为最近一次发布生成增量包，客户端本地 `catalog.json` 的 SHA-256 命中
/// `from` 时只需下载这一个约 0.5MB 的小包；命中不了（跨版本太多或本地被改动）
/// 就退回整包，行为与旧版本一致。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct ResourceDelta {
    /// 该增量包基于哪个 `catalog_sha256` 的版本生成。
    from: String,
    url: String,
    sha256: String,
    size: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct ResourceManifest {
    schema: u32,
    archive_url: String,
    archive_sha256: String,
    archive_size: u64,
    /// 当前资源内容指纹（`catalog.json` 的 SHA-256）。
    ///
    /// 旧版清单没有该字段，因此这里是可选的：缺失时沿用"整包 SHA-256 相同即最新"
    /// 的旧判定，旧客户端读到该字段也只会忽略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog_sha256: Option<String>,
    /// 可用的增量包列表。旧客户端忽略它继续整包下载。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deltas: Vec<ResourceDelta>,
}

pub(crate) async fn refresh(state: &AppState) -> Result<(), String> {
    let _guard = match state.resource_pack_refresh.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            let _existing = state.resource_pack_refresh.lock().await;
            return Ok(());
        }
    };
    update_progress(&state.resource_pack_progress, |progress| {
        *progress = ResourcePackProgress {
            in_progress: true,
            phase: Some("manifest".to_string()),
            ..ResourcePackProgress::default()
        };
    });
    // 下载中切换代理时，先中断旧任务再由这里用新偏好重新开始；
    // 不这样做的话，慢源必须一直下到底，切换代理对当前这次下载毫无作用。
    let result = loop {
        let generation = crate::download_proxy::generation();
        update_progress(&state.resource_pack_progress, |progress| {
            progress.phase = Some("manifest".to_string());
            progress.downloaded = 0;
            progress.total = None;
            progress.proxy = None;
            progress.speed_bps = None;
            progress.mode = None;
            progress.planned_total = None;
        });
        let result = refresh_inner(
            // 大文件下载用专用客户端：共享的 state.http 有 20s 的整请求总时限，
            // 会把“慢但在持续下载”的镜像误判成坏源（详见 download_client 的注释）。
            download_client(),
            &state.asset_cache_dir,
            &state.resource_pack_progress,
            generation,
        )
        .await;
        match result {
            Err(error) if error == crate::download_proxy::SWITCHED => {
                log::info!(
                    target: "app::resource_pack",
                    "event=download_restarted reason=proxy_switched"
                );
            }
            other => break other,
        }
    };
    update_progress(&state.resource_pack_progress, |progress| {
        progress.in_progress = false;
    });
    if let Ok(mut last_error) = state.resource_pack_last_error.lock() {
        *last_error = result.as_ref().err().cloned();
    }
    result
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ResourcePackStatus {
    pub installed: bool,
    pub version: Option<String>,
    pub resource_count: usize,
    pub icon_count: usize,
    pub portrait_count: usize,
    pub last_error: Option<String>,
    pub in_progress: bool,
    pub phase: Option<String>,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub proxy: Option<String>,
    pub speed_bps: Option<f64>,
    /// 本次采用的更新方式：`delta`（增量）或 `archive`（整包）。尚未决定时为 null。
    pub mode: Option<String>,
    /// 本次计划下载的字节数。下载响应头到达前界面用它显示"约 X MB"。
    pub planned_total: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ResourcePackProgress {
    pub in_progress: bool,
    pub phase: Option<String>,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub proxy: Option<String>,
    /// 平滑后的下载速率（字节/秒）；界面用它算 MB/s 和剩余时间。
    pub speed_bps: Option<f64>,
    pub mode: Option<String>,
    pub planned_total: Option<u64>,
}

#[tauri::command]
pub(crate) async fn get_resource_pack_status(
    state: State<'_, AppState>,
) -> Result<ResourcePackStatus, String> {
    let last_error = state
        .resource_pack_last_error
        .lock()
        .ok()
        .and_then(|value| value.clone());
    let catalog = load_catalog(&state.asset_cache_dir)?;
    let progress = state
        .resource_pack_progress
        .lock()
        .map_err(|error| error.to_string())?
        .clone();
    Ok(ResourcePackStatus {
        installed: catalog.is_some(),
        version: catalog.as_ref().map(|value| value.version.clone()),
        resource_count: catalog.as_ref().map_or(0, |value| value.resources.len()),
        icon_count: catalog.as_ref().map_or(0, |value| value.icons.len()),
        portrait_count: catalog.as_ref().map_or(0, |value| value.portraits.len()),
        last_error,
        in_progress: progress.in_progress,
        phase: progress.phase,
        downloaded: progress.downloaded,
        total: progress.total,
        proxy: progress.proxy,
        speed_bps: progress.speed_bps,
        mode: progress.mode,
        planned_total: progress.planned_total,
    })
}

#[tauri::command]
pub(crate) async fn refresh_resource_pack(
    state: State<'_, AppState>,
) -> Result<ResourcePackStatus, String> {
    refresh(&state).await?;
    get_resource_pack_status(state).await
}

async fn refresh_inner(
    client: &reqwest::Client,
    asset_dir: &Path,
    progress: &std::sync::Mutex<ResourcePackProgress>,
    generation: u64,
) -> Result<(), String> {
    let manifest_bytes = fetch_github_bytes(
        client,
        RESOURCE_MANIFEST_URL,
        MAX_MANIFEST_BYTES,
        progress,
        "manifest",
        None,
        generation,
    )
    .await?;
    let mut manifest: ResourceManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("资源包清单无效: {error}"))?;
    validate_manifest(&manifest)?;
    // 增量包只用来省流量，不符合白名单或校验格式的条目直接丢弃：
    // 丢弃后最坏情况是走整包，而不是因为清单里一条坏数据让整个更新失败。
    manifest.deltas.retain(|delta| match validate_delta(delta) {
        Ok(()) => true,
        Err(error) => {
            log::warn!(
                target: "app::resource_pack",
                "event=delta_ignored error={}",
                crate::logging::sanitize_message(&error)
            );
            false
        }
    });

    // 本地指纹用磁盘上的 catalog.json 现算，不依赖已安装 manifest 里是否存了这个字段，
    // 因此旧版本客户端装下的资源包也能直接参与增量判断。
    let local_catalog_sha256 = local_catalog_sha256(asset_dir);
    let installed = load_catalog(asset_dir)?.is_some();
    if installed && is_already_current(asset_dir, &manifest, local_catalog_sha256.as_deref()) {
        log::debug!(target: "app::resource_pack", "event=already_current sha256={}", manifest.archive_sha256);
        return Ok(());
    }

    if let Some(delta) = select_delta(&manifest, local_catalog_sha256.as_deref()) {
        update_progress(progress, |value| {
            value.mode = Some("delta".to_string());
            value.planned_total = Some(delta.size);
        });
        match apply_delta(client, asset_dir, &manifest, delta, progress, generation).await {
            Ok(()) => {
                log::info!(
                    target: "app::resource_pack",
                    "event=delta_installed from={} bytes={}",
                    delta.from,
                    delta.size
                );
                return Ok(());
            }
            Err(error) if error == crate::download_proxy::SWITCHED => return Err(error),
            // 增量只是省流量：任何一步不可信都退回整包，最终结果与旧版本一致。
            Err(error) => log::warn!(
                target: "app::resource_pack",
                "event=delta_failed_fallback_archive error={}",
                crate::logging::sanitize_message(&error)
            ),
        }
    }

    update_progress(progress, |value| {
        value.mode = Some("archive".to_string());
        value.planned_total = Some(manifest.archive_size);
    });
    let archive = fetch_github_bytes(
        client,
        &manifest.archive_url,
        manifest.archive_size,
        progress,
        "archive",
        Some(&manifest.archive_sha256),
        generation,
    )
    .await?;
    if archive.len() as u64 != manifest.archive_size {
        return Err(format!(
            "资源包大小校验失败: expected={}, actual={}",
            manifest.archive_size,
            archive.len()
        ));
    }
    if sha256_hex(&archive) != manifest.archive_sha256.to_ascii_lowercase() {
        return Err("资源包 SHA-256 校验失败".to_string());
    }

    install_archive(asset_dir, &manifest, &archive)?;
    log::info!(
        target: "app::resource_pack",
        "event=installed sha256={} bytes={}",
        manifest.archive_sha256,
        manifest.archive_size
    );
    Ok(())
}

pub(crate) fn load_catalog(asset_dir: &Path) -> Result<Option<AssetCatalog>, String> {
    let path = asset_dir
        .join(crate::paths::RESOURCE_PACK_DIR_NAME)
        .join(crate::paths::CATALOG_FILENAME);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取本地资源包目录失败: {error}")),
    };
    if bytes.is_empty() || bytes.len() as u64 > MAX_CATALOG_BYTES {
        return Err("本地资源包目录大小异常".to_string());
    }
    let catalog: AssetCatalog = serde_json::from_slice(&bytes)
        .map_err(|error| format!("解析本地资源包目录失败: {error}"))?;
    validate_catalog_shape(&catalog)?;
    Ok(Some(catalog))
}

/// 本地已安装资源的内容指纹：直接对磁盘上的 `catalog.json` 取 SHA-256。
///
/// 生产端用同一个值作为 `catalog_sha256` 和增量包的 `from`，因此这里必须是
/// "文件原始字节的哈希"，不能改用重新序列化后的内容。
fn local_catalog_sha256(asset_dir: &Path) -> Option<String> {
    let path = asset_dir
        .join(crate::paths::RESOURCE_PACK_DIR_NAME)
        .join(crate::paths::CATALOG_FILENAME);
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_CATALOG_BYTES {
        return None;
    }
    Some(sha256_hex(&bytes))
}

/// 挑出与本地内容指纹匹配的增量包；没有指纹或没有匹配项时返回 `None`，
/// 调用方据此回退整包。
fn select_delta<'a>(
    manifest: &'a ResourceManifest,
    local_catalog_sha256: Option<&str>,
) -> Option<&'a ResourceDelta> {
    let local = local_catalog_sha256?;
    manifest
        .deltas
        .iter()
        .find(|delta| delta.from.eq_ignore_ascii_case(local))
}

fn is_already_current(
    asset_dir: &Path,
    manifest: &ResourceManifest,
    local_catalog_sha256: Option<&str>,
) -> bool {
    match manifest.catalog_sha256.as_deref() {
        // 内容指纹相同就是最新，与整包压缩产物的哈希或增量包列表无关。
        Some(remote) => {
            local_catalog_sha256.is_some_and(|local| local.eq_ignore_ascii_case(remote))
        }
        // 旧版清单没有内容指纹，只能沿用"整包声明完全相同即最新"。
        None => load_installed_manifest(asset_dir).as_ref() == Some(manifest),
    }
}

fn install_archive(
    asset_dir: &Path,
    manifest: &ResourceManifest,
    archive: &[u8],
) -> Result<(), String> {
    std::fs::create_dir_all(asset_dir).map_err(|error| format!("创建素材目录失败: {error}"))?;
    let staging = asset_dir.join(crate::paths::RESOURCE_PACK_STAGING_DIR_NAME);
    remove_dir_all_resilient(&staging)?;
    std::fs::create_dir_all(&staging)
        .map_err(|error| format!("创建资源包临时目录失败: {error}"))?;

    let result = (|| {
        extract_archive(archive, &staging)?;
        let catalog_path = staging.join(crate::paths::CATALOG_FILENAME);
        let catalog_bytes = std::fs::read(&catalog_path)
            .map_err(|error| format!("资源包缺少 catalog.json: {error}"))?;
        if catalog_bytes.is_empty() || catalog_bytes.len() as u64 > MAX_CATALOG_BYTES {
            return Err("资源包 catalog.json 大小异常".to_string());
        }
        let catalog: AssetCatalog = serde_json::from_slice(&catalog_bytes)
            .map_err(|error| format!("资源包 catalog.json 无效: {error}"))?;
        validate_staged_pack(&catalog, &staging)?;

        let icons_dir = asset_dir.join(crate::paths::ICONS_DIR_NAME);
        std::fs::create_dir_all(&icons_dir)
            .map_err(|error| format!("创建统一图片目录失败: {error}"))?;
        for resource_id in catalog.icons.keys() {
            let bytes = std::fs::read(
                staging
                    .join(crate::paths::ICONS_DIR_NAME)
                    .join(format!("{resource_id}.webp")),
            )
                .map_err(|error| format!("读取资源包图片 {resource_id} 失败: {error}"))?;
            atomic_write_replace(&icons_dir.join(format!("{resource_id}.webp")), &bytes)?;
        }
        cleanup_legacy_icons(&icons_dir, catalog.icons.keys().copied())?;
        let portraits_dir = asset_dir.join(crate::paths::PORTRAITS_DIR_NAME);
        std::fs::create_dir_all(&portraits_dir)
            .map_err(|error| format!("创建角色立绘目录失败: {error}"))?;
        for resource_id in catalog.portraits.keys() {
            let bytes = std::fs::read(
                staging
                    .join(crate::paths::PORTRAITS_DIR_NAME)
                    .join(format!("{resource_id}.webp")),
            )
            .map_err(|error| format!("读取资源包立绘 {resource_id} 失败: {error}"))?;
            atomic_write_replace(&portraits_dir.join(format!("{resource_id}.webp")), &bytes)?;
        }

        let metadata_dir = asset_dir.join(crate::paths::RESOURCE_PACK_DIR_NAME);
        std::fs::create_dir_all(&metadata_dir)
            .map_err(|error| format!("创建资源包状态目录失败: {error}"))?;
        atomic_write_replace(&metadata_dir.join(crate::paths::CATALOG_FILENAME), &catalog_bytes)?;
        let manifest_bytes =
            serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
        atomic_write_replace(&metadata_dir.join(crate::paths::MANIFEST_FILENAME), &manifest_bytes)
    })();

    let _ = remove_dir_all_resilient(&staging);
    result
}

async fn apply_delta(
    client: &reqwest::Client,
    asset_dir: &Path,
    manifest: &ResourceManifest,
    delta: &ResourceDelta,
    progress: &std::sync::Mutex<ResourcePackProgress>,
    generation: u64,
) -> Result<(), String> {
    let payload = fetch_github_bytes(
        client,
        &delta.url,
        delta.size,
        progress,
        "delta",
        Some(&delta.sha256),
        generation,
    )
    .await?;
    if payload.len() as u64 != delta.size {
        return Err(format!(
            "增量包大小校验失败: expected={}, actual={}",
            delta.size,
            payload.len()
        ));
    }
    install_delta(asset_dir, manifest, &payload)
}

/// 把增量包合并进已安装资源。
///
/// 解压与路径白名单与整包安装完全共用；额外要求增量包内每个素材都被新的
/// `catalog.json` 声明，合并后再按完整 catalog 校验一次，避免"只装了一半"
/// 被当成有效状态。
fn install_delta(
    asset_dir: &Path,
    manifest: &ResourceManifest,
    payload: &[u8],
) -> Result<(), String> {
    std::fs::create_dir_all(asset_dir).map_err(|error| format!("创建素材目录失败: {error}"))?;
    let staging = asset_dir.join(crate::paths::RESOURCE_PACK_STAGING_DIR_NAME);
    remove_dir_all_resilient(&staging)?;
    std::fs::create_dir_all(&staging)
        .map_err(|error| format!("创建资源包临时目录失败: {error}"))?;

    let result = (|| {
        extract_archive(payload, &staging)?;
        let catalog_bytes = std::fs::read(staging.join(crate::paths::CATALOG_FILENAME))
            .map_err(|error| format!("增量包缺少 catalog.json: {error}"))?;
        if catalog_bytes.is_empty() || catalog_bytes.len() as u64 > MAX_CATALOG_BYTES {
            return Err("增量包 catalog.json 大小异常".to_string());
        }
        let catalog: AssetCatalog = serde_json::from_slice(&catalog_bytes)
            .map_err(|error| format!("增量包 catalog.json 无效: {error}"))?;
        validate_catalog_shape(&catalog)?;

        let icons_dir = asset_dir.join(crate::paths::ICONS_DIR_NAME);
        std::fs::create_dir_all(&icons_dir)
            .map_err(|error| format!("创建统一图片目录失败: {error}"))?;
        let portraits_dir = asset_dir.join(crate::paths::PORTRAITS_DIR_NAME);
        std::fs::create_dir_all(&portraits_dir)
            .map_err(|error| format!("创建角色立绘目录失败: {error}"))?;

        merge_delta_assets(
            &staging.join(crate::paths::ICONS_DIR_NAME),
            &icons_dir,
            &catalog.icons,
            MAX_ICON_BYTES,
        )?;
        merge_delta_assets(
            &staging.join(crate::paths::PORTRAITS_DIR_NAME),
            &portraits_dir,
            &catalog.portraits,
            MAX_PORTRAIT_BYTES,
        )?;
        cleanup_legacy_icons(&icons_dir, catalog.icons.keys().copied())?;
        // 未变化的素材仍在本地，增量只补变化的部分；合并后必须整体满足新 catalog，
        // 缺任何一个都说明这份增量不适用于当前安装，交回上层回退整包。
        validate_staged_pack(&catalog, asset_dir)?;

        let metadata_dir = asset_dir.join(crate::paths::RESOURCE_PACK_DIR_NAME);
        std::fs::create_dir_all(&metadata_dir)
            .map_err(|error| format!("创建资源包状态目录失败: {error}"))?;
        atomic_write_replace(
            &metadata_dir.join(crate::paths::CATALOG_FILENAME),
            &catalog_bytes,
        )?;
        let manifest_bytes =
            serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
        atomic_write_replace(
            &metadata_dir.join(crate::paths::MANIFEST_FILENAME),
            &manifest_bytes,
        )
    })();

    let _ = remove_dir_all_resilient(&staging);
    result
}

/// 逐个把增量包里的素材写入统一目录；未在 catalog 中声明的文件一律拒绝，
/// 避免增量包成为绕过资源目录校验的额外写入口。
fn merge_delta_assets(
    staging_dir: &Path,
    target_dir: &Path,
    declared: &std::collections::HashMap<i64, String>,
    limit: u64,
) -> Result<(), String> {
    let entries = match std::fs::read_dir(staging_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("读取增量包素材目录失败: {error}")),
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(id_text) = name.strip_suffix(".webp") else {
            continue;
        };
        let id: i64 = id_text
            .parse()
            .map_err(|_| format!("增量包素材文件名无效: {name}"))?;
        if !declared.contains_key(&id) {
            return Err(format!("增量包包含 catalog 未声明的素材: {name}"));
        }
        let bytes = std::fs::read(entry.path())
            .map_err(|error| format!("读取增量素材 {name} 失败: {error}"))?;
        if bytes.len() as u64 > limit || !is_webp(&bytes) {
            return Err(format!("增量素材 {name} 无效"));
        }
        atomic_write_replace(&target_dir.join(&name), &bytes)?;
    }
    Ok(())
}

/// 删除目录，带少量重试。
///
/// Windows 上刚写入的文件可能被索引或安全软件短暂占用，直接 `remove_dir_all`
/// 会偶发 `ERROR_DIR_NOT_EMPTY`。资源包安装本来就会在下次开始时重试清理，
/// 但若把这种瞬时占用当成永久失败，用户会看到一次本可自愈的更新失败。
fn remove_dir_all_resilient(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    let mut last_error = None;
    for attempt in 0..5 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
                }
            }
        }
    }
    Err(format!(
        "清理资源包临时目录失败: {}",
        last_error
            .map(|error| error.to_string())
            .unwrap_or_default()
    ))
}

fn cleanup_legacy_icons(
    icons_dir: &Path,
    resource_ids: impl IntoIterator<Item = i64>,
) -> Result<(), String> {
    let ids: std::collections::HashSet<String> = resource_ids
        .into_iter()
        .map(|id| format!("{id}-"))
        .collect();
    let entries =
        std::fs::read_dir(icons_dir).map_err(|error| format!("读取旧版素材目录失败: {error}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".webp") {
            continue;
        }
        let Some((prefix, hash)) = name
            .strip_suffix(".webp")
            .and_then(|value| value.split_once('-'))
        else {
            continue;
        };
        if ids.contains(&format!("{prefix}-"))
            && !hash.is_empty()
            && hash.chars().all(|character| character.is_ascii_hexdigit())
        {
            std::fs::remove_file(&path)
                .map_err(|error| format!("清理旧版素材 {} 失败: {error}", path.display()))?;
        }
    }
    Ok(())
}

fn extract_archive(archive: &[u8], output_dir: &Path) -> Result<(), String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(archive))
        .map_err(|error| format!("资源包压缩文件无效: {error}"))?;
    if zip.len() == 0 || zip.len() > MAX_ARCHIVE_ENTRIES {
        return Err("资源包文件数量异常".to_string());
    }

    let mut total_size = 0_u64;
    for index in 0..zip.len() {
        let mut entry = zip
            .by_index(index)
            .map_err(|error| format!("读取资源包条目失败: {error}"))?;
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| "资源包包含不安全路径".to_string())?
            .to_path_buf();
        let relative = enclosed
            .strip_prefix(crate::paths::RESOURCE_PACK_DIR_NAME)
            .unwrap_or(&enclosed);
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        if relative_text.is_empty() || entry.is_dir() {
            continue;
        }
        let is_catalog = relative_text == crate::paths::CATALOG_FILENAME;
        let is_icon = is_valid_icon_path(&relative_text);
        let is_portrait = is_valid_portrait_path(&relative_text);
        if !is_catalog && !is_icon && !is_portrait {
            return Err(format!("资源包包含未知文件: {relative_text}"));
        }
        let limit = if is_catalog {
            MAX_CATALOG_BYTES
        } else if is_portrait {
            MAX_PORTRAIT_BYTES
        } else {
            MAX_ICON_BYTES
        };
        if entry.size() == 0 || entry.size() > limit {
            return Err(format!("资源包文件大小异常: {relative_text}"));
        }
        total_size = total_size.saturating_add(entry.size());
        if total_size > MAX_EXTRACTED_BYTES {
            return Err("资源包解压后超过大小限制".to_string());
        }
        let output = output_dir.join(relative);
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("创建资源包目录失败: {error}"))?;
        }
        let mut file =
            File::create(&output).map_err(|error| format!("创建资源包文件失败: {error}"))?;
        let copied = std::io::copy(&mut entry.by_ref().take(limit + 1), &mut file)
            .map_err(|error| format!("解压资源包文件失败: {error}"))?;
        if copied == 0 || copied > limit {
            return Err(format!("资源包文件解压大小异常: {relative_text}"));
        }
    }
    Ok(())
}

fn validate_staged_pack(catalog: &AssetCatalog, dir: &Path) -> Result<(), String> {
    validate_catalog_shape(catalog)?;
    for resource_id in catalog.icons.keys() {
        let path = dir
            .join(crate::paths::ICONS_DIR_NAME)
            .join(format!("{resource_id}.webp"));
        let bytes = std::fs::read(&path)
            .map_err(|_| format!("资源包缺少 catalog 声明的图片 {resource_id}"))?;
        if bytes.len() as u64 > MAX_ICON_BYTES || !is_webp(&bytes) {
            return Err(format!("资源包图片 {resource_id} 无效"));
        }
    }
    for resource_id in catalog.portraits.keys() {
        let path = dir
            .join(crate::paths::PORTRAITS_DIR_NAME)
            .join(format!("{resource_id}.webp"));
        let bytes = std::fs::read(&path)
            .map_err(|_| format!("资源包缺少 catalog 声明的立绘 {resource_id}"))?;
        if bytes.len() as u64 > MAX_PORTRAIT_BYTES || !is_webp(&bytes) {
            return Err(format!("资源包立绘 {resource_id} 无效"));
        }
    }
    Ok(())
}

fn validate_catalog_shape(catalog: &AssetCatalog) -> Result<(), String> {
    if catalog.version.trim().is_empty() || catalog.resources.is_empty() || catalog.icons.is_empty()
    {
        return Err("资源包目录内容为空".to_string());
    }
    if !catalog.resources.iter().all(|resource| {
        resource.resource_id > 0
            && (3..=5).contains(&resource.quality_level)
            && matches!(resource.resource_type.as_str(), "role" | "weapon")
            && !resource.name.trim().is_empty()
    }) {
        return Err("资源包物品目录包含无效数据".to_string());
    }
    if !catalog
        .icons
        .iter()
        .all(|(id, path)| *id > 0 && path == &format!("{id}.webp"))
    {
        return Err("资源包图片路径无效".to_string());
    }
    if !catalog
        .portraits
        .iter()
        .all(|(id, path)| *id > 0 && path == &format!("{id}.webp"))
    {
        return Err("资源包立绘路径无效".to_string());
    }
    Ok(())
}

fn validate_manifest(manifest: &ResourceManifest) -> Result<(), String> {
    if manifest.schema != 1
        || manifest.archive_size == 0
        || manifest.archive_size > MAX_ARCHIVE_BYTES
        || !is_sha256(&manifest.archive_sha256)
        || manifest
            .catalog_sha256
            .as_deref()
            .is_some_and(|value| !is_sha256(value))
    {
        return Err("资源包清单校验信息无效".to_string());
    }
    let parsed =
        url::Url::parse(&manifest.archive_url).map_err(|_| "资源包下载地址无效".to_string())?;
    let path = parsed.path();
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("github.com")
        || !path.starts_with("/juliy819/wuwa-gacha-tool-resources/releases/download/resources-")
        || !path.ends_with("/resource-pack.zip")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("资源包下载地址不在允许范围内".to_string());
    }
    Ok(())
}

/// 增量包条目校验：只接受本仓库 Release 下的 `resource-pack-delta-*.zip`，
/// 大小、`from` 与 SHA-256 都必须成立，否则该条目在下载前就被丢弃。
fn validate_delta(delta: &ResourceDelta) -> Result<(), String> {
    if delta.size == 0
        || delta.size > MAX_DELTA_BYTES
        || !is_sha256(&delta.sha256)
        || !is_sha256(&delta.from)
    {
        return Err("增量包校验信息无效".to_string());
    }
    let parsed = url::Url::parse(&delta.url).map_err(|_| "增量包下载地址无效".to_string())?;
    let path = parsed.path();
    let file = path.rsplit('/').next().unwrap_or_default();
    if parsed.scheme() != "https"
        || parsed.host_str() != Some("github.com")
        || !path.starts_with("/juliy819/wuwa-gacha-tool-resources/releases/download/resources-")
        || !file.starts_with("resource-pack-delta-")
        || !file.ends_with(".zip")
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("增量包下载地址不在允许范围内".to_string());
    }
    Ok(())
}

async fn fetch_github_bytes(
    client: &reqwest::Client,
    url: &str,
    max_size: u64,
    progress: &std::sync::Mutex<ResourcePackProgress>,
    phase: &str,
    expected_sha256: Option<&str>,
    generation: u64,
) -> Result<Vec<u8>, String> {
    let mut errors = Vec::new();
    for (source, candidate) in crate::download_proxy::sources(url) {
        if crate::download_proxy::generation() != generation {
            return Err(crate::download_proxy::SWITCHED.to_string());
        }
        update_progress(progress, |value| {
            value.phase = Some(phase.to_string());
            value.downloaded = 0;
            value.total = None;
            value.proxy = Some(source.to_string());
            value.speed_bps = None;
        });
        match fetch_bytes_once(client, &candidate, max_size, progress, generation).await {
            Ok(bytes) => {
                if let Some(expected) = expected_sha256 {
                    if sha256_hex(&bytes) != expected.to_ascii_lowercase() {
                        errors.push(format!("{source}: SHA-256 校验失败"));
                        continue;
                    }
                }
                log::info!(target: "app::resource_pack", "event=download_succeeded source={source} bytes={}", bytes.len());
                return Ok(bytes);
            }
            // 代理被切换不是这个源“坏了”，直接交回上层重新开始，不要继续换源。
            Err(error) if error == crate::download_proxy::SWITCHED => return Err(error),
            Err(error) => errors.push(format!("{source}: {error}")),
        }
    }
    Err(format!("资源包下载失败: {}", errors.join("; ")))
}

async fn fetch_bytes_once(
    client: &reqwest::Client,
    url: &str,
    max_size: u64,
    progress: &std::sync::Mutex<ResourcePackProgress>,
    generation: u64,
) -> Result<Vec<u8>, String> {
    // 建连也按 500ms 切片轮询：用户切代理时不用等探活超时结束。
    let mut request = Box::pin(client.get(url).send());
    let started = std::time::Instant::now();
    let response = loop {
        match tokio::time::timeout(std::time::Duration::from_millis(500), &mut request).await {
            Ok(result) => break result.map_err(|error| error.to_string())?,
            Err(_) => {
                if crate::download_proxy::generation() != generation {
                    return Err(crate::download_proxy::SWITCHED.to_string());
                }
                if started.elapsed() >= SOURCE_PROBE_TIMEOUT {
                    return Err(format!(
                        "建连超时（{}s 未响应）",
                        SOURCE_PROBE_TIMEOUT.as_secs()
                    ));
                }
            }
        }
    };
    let mut response = response;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_size)
    {
        return Err("响应超过大小限制".to_string());
    }
    let expected_length = response.content_length();
    update_progress(progress, |value| {
        value.total = expected_length;
    });
    let mut bytes = Vec::new();
    // 每个数据块只判“是否卡死”：资源包在慢速镜像上要下几十秒到几分钟，
    // 用总时限判定会把正常下载中途掐断并误判成坏源。
    // 同时每 1s 检查一次代理版本，让“下载中切换代理”能立刻停手重来。
    let mut idle = std::time::Duration::ZERO;
    // 速率按 500ms 窗口采样，再做 0.6/0.4 的指数平滑，避免单块抖动或缓冲放大。
    let mut speed_bps = 0_f64;
    let mut sample_at = std::time::Instant::now();
    let mut sample_bytes = 0_u64;
    loop {
        if crate::download_proxy::generation() != generation {
            log::info!(target: "app::resource_pack", "event=download_cancelled reason=proxy_switched");
            return Err(crate::download_proxy::SWITCHED.to_string());
        }
        let chunk =
            match tokio::time::timeout(std::time::Duration::from_secs(1), response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    idle = std::time::Duration::ZERO;
                    chunk
                }
                Ok(Ok(None)) => break,
                Ok(Err(error)) => {
                    return Err(format!("下载中断（已收到 {} 字节）: {error}", bytes.len()))
                }
                Err(_) => {
                    idle += std::time::Duration::from_secs(1);
                    if idle >= SOURCE_IDLE_TIMEOUT {
                        return Err(format!(
                            "传输停滞（{}s 无新数据），已收到 {} 字节",
                            SOURCE_IDLE_TIMEOUT.as_secs(),
                            bytes.len()
                        ));
                    }
                    continue;
                }
            };
        if bytes.len().saturating_add(chunk.len()) as u64 > max_size {
            return Err("响应超过大小限制".to_string());
        }
        bytes.extend_from_slice(&chunk);
        sample_bytes += chunk.len() as u64;
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(sample_at);
        if elapsed >= SPEED_SAMPLE_INTERVAL {
            let instant_bps = sample_bytes as f64 / elapsed.as_secs_f64();
            speed_bps = if speed_bps == 0.0 {
                instant_bps
            } else {
                speed_bps * 0.6 + instant_bps * 0.4
            };
            sample_at = now;
            sample_bytes = 0;
            update_progress(progress, |value| {
                value.downloaded = bytes.len() as u64;
                value.speed_bps = Some(speed_bps);
            });
        } else {
            update_progress(progress, |value| {
                value.downloaded = bytes.len() as u64;
            });
        }
    }
    if bytes.is_empty() {
        return Err("响应为空".to_string());
    }
    if let Some(expected) = expected_length {
        if bytes.len() as u64 != expected {
            return Err(format!(
                "响应长度不完整: expected={expected}, actual={}",
                bytes.len()
            ));
        }
    }
    Ok(bytes)
}

fn update_progress(
    progress: &std::sync::Mutex<ResourcePackProgress>,
    update: impl FnOnce(&mut ResourcePackProgress),
) {
    if let Ok(mut value) = progress.lock() {
        update(&mut value);
    }
}

fn load_installed_manifest(asset_dir: &Path) -> Option<ResourceManifest> {
    let bytes = std::fs::read(
        asset_dir
            .join(crate::paths::RESOURCE_PACK_DIR_NAME)
            .join(crate::paths::MANIFEST_FILENAME),
    )
    .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn atomic_write_replace(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "目标路径无父目录".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| format!("创建目标目录失败: {error}"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "目标文件名无效".to_string())?;
    let temp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    let backup = parent.join(format!(".{name}.{}.old", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let _ = std::fs::remove_file(&backup);
    let mut file = File::create(&temp).map_err(|error| format!("创建临时文件失败: {error}"))?;
    file.write_all(bytes)
        .map_err(|error| format!("写入临时文件失败: {error}"))?;
    file.flush()
        .map_err(|error| format!("提交临时文件失败: {error}"))?;

    if !path.exists() {
        return std::fs::rename(&temp, path).map_err(|error| format!("提交文件失败: {error}"));
    }
    std::fs::rename(path, &backup).map_err(|error| format!("备份旧文件失败: {error}"))?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::rename(&backup, path);
        let _ = std::fs::remove_file(&temp);
        return Err(format!("提交新文件失败: {error}"));
    }
    let _ = std::fs::remove_file(&backup);
    Ok(())
}

fn is_valid_icon_path(path: &str) -> bool {
    let prefix = format!("{}/", crate::paths::ICONS_DIR_NAME);
    let Some(name) = path.strip_prefix(&prefix) else {
        return false;
    };
    let Some(id) = name.strip_suffix(".webp") else {
        return false;
    };
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_valid_portrait_path(path: &str) -> bool {
    let prefix = format!("{}/", crate::paths::PORTRAITS_DIR_NAME);
    let Some(name) = path.strip_prefix(&prefix) else {
        return false;
    };
    !name.contains('/')
        && name.strip_suffix(".webp").is_some_and(|id| {
            !id.is_empty() && id.chars().all(|character| character.is_ascii_digit())
        })
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::GachaResource;
    use std::path::PathBuf;

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "wuwa-resource-pack-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    /// 大文件下载的超时策略回归：不能有“整请求总时限”把慢但在下完的源掐掉。
    /// 19.5MB 的包实测最快镜像也只有 130~400KB/s（需要 50~150s），
    /// 所以策略必须是“探活 + 块间空闲”，而不是总时长。
    #[test]
    fn large_download_timeouts_allow_slow_but_progressing_sources() {
        assert!(SOURCE_PROBE_TIMEOUT >= std::time::Duration::from_secs(5));
        assert!(SOURCE_PROBE_TIMEOUT <= std::time::Duration::from_secs(15));
        assert!(SOURCE_IDLE_TIMEOUT >= std::time::Duration::from_secs(20));
    }

    fn webp(marker: u8) -> Vec<u8> {
        let mut bytes = b"RIFFxxxxWEBP".to_vec();
        bytes.push(marker);
        bytes
    }

    fn catalog(icon_id: i64) -> AssetCatalog {
        AssetCatalog {
            version: "test".to_string(),
            icons: [(icon_id, format!("{icon_id}.webp"))].into(),
            portraits: std::collections::HashMap::new(),
            resources: vec![GachaResource {
                resource_id: icon_id,
                name: "测试资源".to_string(),
                quality_level: 5,
                resource_type: "role".to_string(),
                signature_weapon_id: None,
                release_order: None,
            }],
        }
    }

    fn archive(
        catalog: &AssetCatalog,
        icon_id: i64,
        icon: Option<&[u8]>,
        portrait: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut output);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file(
                format!(
                    "{}/{}",
                    crate::paths::RESOURCE_PACK_DIR_NAME,
                    crate::paths::CATALOG_FILENAME
                ),
                options,
            )
            .unwrap();
            zip.write_all(&serde_json::to_vec(catalog).unwrap())
                .unwrap();
            if let Some(icon) = icon {
                zip.start_file(
                    format!(
                        "{}/{}/{icon_id}.webp",
                        crate::paths::RESOURCE_PACK_DIR_NAME,
                        crate::paths::ICONS_DIR_NAME
                    ),
                    options,
                )
                .unwrap();
                zip.write_all(icon).unwrap();
            }
            if let Some(portrait) = portrait {
                zip.start_file(
                    format!(
                        "{}/{}/{icon_id}.webp",
                        crate::paths::RESOURCE_PACK_DIR_NAME,
                        crate::paths::PORTRAITS_DIR_NAME
                    ),
                    options,
                )
                .unwrap();
                zip.write_all(portrait).unwrap();
            }
            zip.finish().unwrap();
        }
        output.into_inner()
    }

    fn manifest_for(archive: &[u8]) -> ResourceManifest {
        ResourceManifest {
            schema: 1,
            archive_url: "https://github.com/juliy819/wuwa-gacha-tool-resources/releases/download/resources-1/resource-pack.zip".to_string(),
            archive_sha256: sha256_hex(archive),
            archive_size: archive.len() as u64,
            catalog_sha256: None,
            deltas: Vec::new(),
        }
    }

    fn delta_for(from: String, payload: &[u8]) -> ResourceDelta {
        ResourceDelta {
            from,
            url: "https://github.com/juliy819/wuwa-gacha-tool-resources/releases/download/resources-1/resource-pack-delta-from-aaaaaaaa.zip".to_string(),
            sha256: sha256_hex(payload),
            size: payload.len() as u64,
        }
    }

    fn zip_entries(
        catalog: &AssetCatalog,
        icons: &[(i64, Vec<u8>)],
        portraits: &[(i64, Vec<u8>)],
    ) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut output);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file(
                format!(
                    "{}/{}",
                    crate::paths::RESOURCE_PACK_DIR_NAME,
                    crate::paths::CATALOG_FILENAME
                ),
                options,
            )
            .unwrap();
            zip.write_all(&serde_json::to_vec(catalog).unwrap())
                .unwrap();
            for (id, bytes) in icons {
                zip.start_file(
                    format!(
                        "{}/{}/{id}.webp",
                        crate::paths::RESOURCE_PACK_DIR_NAME,
                        crate::paths::ICONS_DIR_NAME
                    ),
                    options,
                )
                .unwrap();
                zip.write_all(bytes).unwrap();
            }
            for (id, bytes) in portraits {
                zip.start_file(
                    format!(
                        "{}/{}/{id}.webp",
                        crate::paths::RESOURCE_PACK_DIR_NAME,
                        crate::paths::PORTRAITS_DIR_NAME
                    ),
                    options,
                )
                .unwrap();
                zip.write_all(bytes).unwrap();
            }
            zip.finish().unwrap();
        }
        output.into_inner()
    }

    fn two_icon_catalog() -> AssetCatalog {
        let mut catalog = catalog(1104);
        catalog.icons.insert(1203, "1203.webp".to_string());
        catalog.resources.push(GachaResource {
            resource_id: 1203,
            name: "新角色".to_string(),
            quality_level: 5,
            resource_type: "role".to_string(),
            signature_weapon_id: None,
            release_order: Some(0),
        });
        catalog
    }

    #[test]
    fn installs_icons_into_the_single_shared_directory() {
        let root = test_dir("install");
        let icon = webp(1);
        let portrait = webp(2);
        let mut catalog = catalog(1104);
        catalog.portraits.insert(1104, "1104.webp".to_string());
        let archive = archive(&catalog, 1104, Some(&icon), Some(&portrait));
        install_archive(&root, &manifest_for(&archive), &archive).unwrap();

        assert_eq!(
            std::fs::read(root.join(crate::paths::ICONS_DIR_NAME).join("1104.webp")).unwrap(),
            icon
        );
        assert_eq!(
            std::fs::read(root.join(crate::paths::PORTRAITS_DIR_NAME).join("1104.webp")).unwrap(),
            portrait
        );
        assert!(root
            .join(crate::paths::RESOURCE_PACK_DIR_NAME)
            .join(crate::paths::CATALOG_FILENAME)
            .is_file());
        assert!(!root
            .join(crate::paths::RESOURCE_PACK_DIR_NAME)
            .join(crate::paths::ICONS_DIR_NAME)
            .join("1104.webp")
            .exists());
        assert!(!root.join(crate::paths::RESOURCE_PACK_STAGING_DIR_NAME).exists());
        let _ = remove_dir_all_resilient(&root);
    }

    #[test]
    fn cleans_legacy_hashed_icons_after_pack_install() {
        let root = test_dir("legacy-cleanup");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("1104.webp"), webp(1)).unwrap();
        std::fs::write(root.join("1104-abcdef0123456789.webp"), webp(1)).unwrap();
        std::fs::write(root.join("9999-abcdef0123456789.webp"), webp(1)).unwrap();

        cleanup_legacy_icons(&root, [1104]).unwrap();

        assert!(root.join("1104.webp").exists());
        assert!(!root.join("1104-abcdef0123456789.webp").exists());
        assert!(root.join("9999-abcdef0123456789.webp").exists());
        let _ = remove_dir_all_resilient(&root);
    }

    #[test]
    fn invalid_new_pack_keeps_existing_catalog_and_icon() {
        let root = test_dir("preserve");
        std::fs::create_dir_all(root.join(crate::paths::RESOURCE_PACK_DIR_NAME)).unwrap();
        std::fs::create_dir_all(root.join(crate::paths::ICONS_DIR_NAME)).unwrap();
        let old_catalog = serde_json::to_vec(&catalog(1104)).unwrap();
        let old_icon = webp(1);
        std::fs::write(
            root.join(crate::paths::RESOURCE_PACK_DIR_NAME)
                .join(crate::paths::CATALOG_FILENAME),
            &old_catalog,
        )
        .unwrap();
        std::fs::write(
            root.join(crate::paths::ICONS_DIR_NAME)
                .join("1104.webp"),
            &old_icon,
        )
        .unwrap();

        let invalid = archive(&catalog(1203), 1203, None, None);
        assert!(install_archive(&root, &manifest_for(&invalid), &invalid).is_err());
        assert_eq!(
            std::fs::read(
                root.join(crate::paths::RESOURCE_PACK_DIR_NAME)
                    .join(crate::paths::CATALOG_FILENAME)
            )
            .unwrap(),
            old_catalog
        );
        assert_eq!(
            std::fs::read(root.join(crate::paths::ICONS_DIR_NAME).join("1104.webp")).unwrap(),
            old_icon
        );
        let _ = remove_dir_all_resilient(&root);
    }

    #[test]
    fn rejects_unsafe_manifest_urls_and_icon_paths() {
        let mut manifest = manifest_for(b"archive");
        manifest.archive_url = "https://example.com/resource-pack.zip".to_string();
        assert!(validate_manifest(&manifest).is_err());
        assert!(is_valid_icon_path("icons/1104.webp"));
        assert!(!is_valid_icon_path("icons/../1104.webp"));
        assert!(!is_valid_icon_path("other/1104.webp"));
        assert!(is_valid_portrait_path("portraits/1104.webp"));
        assert!(!is_valid_portrait_path("portraits/../1104.webp"));
    }

    #[test]
    fn delta_urls_must_point_at_this_repository_release() {
        let payload = webp(1);
        let from = sha256_hex(b"catalog");
        assert!(validate_delta(&delta_for(from.clone(), &payload)).is_ok());

        let mut foreign = delta_for(from.clone(), &payload);
        foreign.url =
            "https://example.com/juliy819/wuwa-gacha-tool-resources/releases/download/resources-1/resource-pack-delta-a.zip"
                .to_string();
        assert!(validate_delta(&foreign).is_err());

        let mut wrong_asset = delta_for(from.clone(), &payload);
        wrong_asset.url = wrong_asset
            .url
            .replace("resource-pack-delta-from-aaaaaaaa.zip", "resource-pack.zip");
        assert!(validate_delta(&wrong_asset).is_err());

        let mut bad_from = delta_for("not-a-sha".to_string(), &payload);
        bad_from.from = "not-a-sha".to_string();
        assert!(validate_delta(&bad_from).is_err());

        let mut query = delta_for(from, &payload);
        query.url = format!("{}?raw=1", query.url);
        assert!(validate_delta(&query).is_err());
    }

    /// 增量安装必须只覆盖变化文件：未变化的素材保持原样，catalog 与 manifest
    /// 最后一次性替换，装完后本地指纹正好等于清单里的 `catalog_sha256`。
    #[test]
    fn applies_delta_on_top_of_the_installed_pack() {
        let root = test_dir("delta-merge");
        let old_icon = webp(1);
        let old_portrait = webp(2);
        let mut old_catalog = catalog(1104);
        old_catalog.portraits.insert(1104, "1104.webp".to_string());
        let old_archive = archive(&old_catalog, 1104, Some(&old_icon), Some(&old_portrait));
        install_archive(&root, &manifest_for(&old_archive), &old_archive).unwrap();
        let local_sha = local_catalog_sha256(&root).unwrap();

        let mut new_catalog = two_icon_catalog();
        new_catalog.portraits.insert(1203, "1203.webp".to_string());
        let new_icon = webp(3);
        let new_portrait = webp(4);
        let payload = zip_entries(
            &new_catalog,
            &[(1203, new_icon.clone())],
            &[(1203, new_portrait.clone())],
        );
        let mut manifest = manifest_for(&old_archive);
        manifest.catalog_sha256 = Some(sha256_hex(&serde_json::to_vec(&new_catalog).unwrap()));
        manifest.deltas = vec![delta_for(local_sha.clone(), &payload)];
        assert!(validate_manifest(&manifest).is_ok());

        install_delta(&root, &manifest, &payload).unwrap();

        assert_eq!(
            std::fs::read(root.join(crate::paths::ICONS_DIR_NAME).join("1203.webp")).unwrap(),
            new_icon
        );
        assert_eq!(
            std::fs::read(
                root.join(crate::paths::PORTRAITS_DIR_NAME)
                    .join("1203.webp")
            )
            .unwrap(),
            new_portrait
        );
        assert_eq!(
            std::fs::read(root.join(crate::paths::ICONS_DIR_NAME).join("1104.webp")).unwrap(),
            old_icon
        );
        assert_eq!(
            local_catalog_sha256(&root).unwrap(),
            manifest.catalog_sha256.clone().unwrap()
        );
        assert_eq!(
            load_installed_manifest(&root).unwrap().deltas,
            manifest.deltas
        );
        assert!(!root
            .join(crate::paths::RESOURCE_PACK_STAGING_DIR_NAME)
            .exists());
        let _ = remove_dir_all_resilient(&root);
    }

    /// 增量包不能写入 catalog 未声明的文件，失败时本地状态保持不变。
    #[test]
    fn delta_cannot_introduce_assets_outside_the_catalog() {
        let root = test_dir("delta-undeclared");
        let old_catalog = catalog(1104);
        let old_archive = archive(&old_catalog, 1104, Some(&webp(1)), None);
        install_archive(&root, &manifest_for(&old_archive), &old_archive).unwrap();
        let local_sha = local_catalog_sha256(&root).unwrap();

        let new_catalog = two_icon_catalog();
        let payload = zip_entries(&new_catalog, &[(9999, webp(9))], &[]);
        let manifest = manifest_for(&old_archive);
        let error = install_delta(&root, &manifest, &payload).unwrap_err();
        assert!(error.contains("未声明"), "unexpected error: {error}");
        assert_eq!(local_catalog_sha256(&root).unwrap(), local_sha);
        assert!(!root
            .join(crate::paths::ICONS_DIR_NAME)
            .join("9999.webp")
            .exists());
        let _ = remove_dir_all_resilient(&root);
    }

    /// 本地指纹只应命中与之匹配的那一条增量包；指纹未知或没有对应项时回退整包。
    #[test]
    fn selects_the_delta_that_matches_the_local_fingerprint() {
        let local = sha256_hex(b"local-catalog");
        let mut manifest = manifest_for(b"archive");
        manifest.deltas = vec![
            delta_for(sha256_hex(b"older-catalog"), &webp(1)),
            delta_for(local.clone(), &webp(2)),
        ];

        let selected = select_delta(&manifest, Some(&local)).expect("匹配的增量包应被选中");
        assert_eq!(selected.size, webp(2).len() as u64);
        assert!(select_delta(&manifest, Some(&sha256_hex(b"unknown"))).is_none());
        assert!(select_delta(&manifest, None).is_none());
    }

    /// 判断"已是最新"用内容指纹，而不是整包压缩产物哈希或增量列表。
    #[test]
    fn current_state_is_decided_by_catalog_fingerprint() {
        let root = test_dir("delta-current");
        let catalog = catalog(1104);
        let archive = archive(&catalog, 1104, Some(&webp(1)), None);
        install_archive(&root, &manifest_for(&archive), &archive).unwrap();
        let local_sha = local_catalog_sha256(&root).unwrap();

        let mut repacked = manifest_for(b"another-compression-of-the-same-content");
        repacked.catalog_sha256 = Some(local_sha.clone());
        assert!(is_already_current(&root, &repacked, Some(&local_sha)));

        let mut newer = manifest_for(&archive);
        newer.catalog_sha256 = Some(sha256_hex(b"other-content"));
        assert!(!is_already_current(&root, &newer, Some(&local_sha)));

        // 旧清单没有指纹字段时退回"整包声明完全相同即最新"。
        let legacy = manifest_for(&archive);
        assert!(is_already_current(&root, &legacy, Some(&local_sha)));
        let _ = remove_dir_all_resilient(&root);
    }

    #[tokio::test]
    #[ignore = "requires the public GitHub Release"]
    async fn installs_the_public_release_end_to_end() {
        let root = test_dir("online");
        // 用生产同一套下载客户端：19.5MB 的资源包在实测速率下要 50~150s，
        // 之前这里用 30s 总超时的客户端，必然下不完（这也是它一直失效的原因）。
        let client = download_client();
        let progress = std::sync::Mutex::new(ResourcePackProgress::default());
        refresh_inner(client, &root, &progress, crate::download_proxy::generation())
            .await
            .unwrap();
        let catalog = load_catalog(&root).unwrap().unwrap();
        assert!(catalog.resources.len() >= 100);
        assert!(catalog.icons.len() >= 100);
        assert_eq!(
            std::fs::read_dir(root.join(crate::paths::ICONS_DIR_NAME))
                .unwrap()
                .count(),
            catalog.icons.len()
        );

        // 远程更新失败不会参与本地读取，已安装 catalog 和统一目录仍然可用。
        let offline = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap())
            .timeout(std::time::Duration::from_secs(1))
            .build()
            .unwrap();
        assert!(fetch_github_bytes(
            &offline,
            RESOURCE_MANIFEST_URL,
            MAX_MANIFEST_BYTES,
            &progress,
            "manifest",
            None,
            crate::download_proxy::generation(),
        )
        .await
        .is_err());
        assert!(load_catalog(&root).unwrap().is_some());
        assert_eq!(
            std::fs::read_dir(root.join(crate::paths::ICONS_DIR_NAME))
                .unwrap()
                .count(),
            catalog.icons.len()
        );
        let _ = remove_dir_all_resilient(&root);
    }
}
