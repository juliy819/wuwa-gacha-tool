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

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
struct ResourceManifest {
    schema: u32,
    archive_url: String,
    archive_sha256: String,
    archive_size: u64,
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
    let manifest: ResourceManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("资源包清单无效: {error}"))?;
    validate_manifest(&manifest)?;

    if load_installed_manifest(asset_dir).as_ref() == Some(&manifest)
        && load_catalog(asset_dir)?.is_some()
    {
        log::debug!(target: "app::resource_pack", "event=already_current sha256={}", manifest.archive_sha256);
        return Ok(());
    }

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

fn install_archive(
    asset_dir: &Path,
    manifest: &ResourceManifest,
    archive: &[u8],
) -> Result<(), String> {
    std::fs::create_dir_all(asset_dir).map_err(|error| format!("创建素材目录失败: {error}"))?;
    let staging = asset_dir.join(crate::paths::RESOURCE_PACK_STAGING_DIR_NAME);
    if staging.exists() {
        std::fs::remove_dir_all(&staging)
            .map_err(|error| format!("清理资源包临时目录失败: {error}"))?;
    }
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

    let _ = std::fs::remove_dir_all(&staging);
    result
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
        }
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
        std::fs::remove_dir_all(root).unwrap();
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
        std::fs::remove_dir_all(root).unwrap();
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
        std::fs::remove_dir_all(root).unwrap();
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
        std::fs::remove_dir_all(root).unwrap();
    }
}
