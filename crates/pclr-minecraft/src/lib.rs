pub mod launcher;
pub mod loaders;

use pclr_compat_pcl::PclIni;
use pclr_download::{DownloadError, DownloadProgress, DownloadTask, Downloader, MirrorMode, rewrite_urls};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::fs;

const VERSION_MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

#[derive(Debug, Error)]
pub enum MinecraftError {
    #[error("下载失败: {0}")]
    Download(#[from] DownloadError),
    #[error("文件读写失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("清单解析失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("版本名称无效: {0}")]
    InvalidVersionName(String),
    #[error("版本元数据缺失字段: {0}")]
    MissingField(&'static str),
    #[error("加载器安装失败: {0}")]
    LoaderInstall(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionManifest {
    pub latest: LatestVersions,
    pub versions: Vec<ManifestVersion>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatestVersions {
    pub release: String,
    pub snapshot: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestVersion {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    #[serde(rename = "releaseTime")]
    pub release_time: String,
    #[serde(default)]
    pub sha1: Option<String>,
}

impl ManifestVersion {
    pub fn kind_label(&self) -> &'static str {
        match self.kind.as_str() {
            "release" => "正式版",
            "snapshot" => "快照版",
            "old_beta" => "远古 Beta",
            "old_alpha" => "远古 Alpha",
            _ => "其他",
        }
    }

    pub fn release_date(&self) -> &str {
        self.release_time.get(..10).unwrap_or(&self.release_time)
    }
}

/// Fetches Minecraft's official version manifest (BMCLAPI first or Official first),
/// caching it strictly inside `<PCLR_ROOT>\PCLR\cache\manifests\`.
pub async fn fetch_version_manifest(
    downloader: &Downloader,
    mirror: MirrorMode,
    manifests_cache_dir: &Path,
) -> Result<VersionManifest, MinecraftError> {
    let urls = rewrite_urls(VERSION_MANIFEST_URL, mirror);
    let cache_file = manifests_cache_dir.join("version_manifest_v2.json");

    match downloader.fetch_text(&urls).await {
        Ok(raw) => {
            let parsed: VersionManifest = serde_json::from_str(&raw)?;
            let _ = fs::create_dir_all(manifests_cache_dir).await;
            let _ = fs::write(&cache_file, &raw).await;
            Ok(parsed)
        }
        Err(err) => {
            if let Ok(cached) = fs::read_to_string(&cache_file).await
                && let Ok(parsed) = serde_json::from_str::<VersionManifest>(&cached)
            {
                return Ok(parsed);
            }
            Err(MinecraftError::Download(err))
        }
    }
}

/// Sanitizes a custom version directory name while preserving Unicode, spaces,
/// and full-width Chinese parentheses (e.g., `1.20.1-Fabric 0.17.2（平方）`).
pub fn sanitize_version_name(input: &str) -> Result<String, MinecraftError> {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(MinecraftError::InvalidVersionName("版本名不能为空".into()));
    }
    const FORBIDDEN: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    if trimmed.chars().any(|c| FORBIDDEN.contains(&c) || c.is_control()) {
        return Err(MinecraftError::InvalidVersionName(
            "版本名不能包含 < > : \" / \\ | ? * 等路径非法字符".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Installs a complete vanilla Minecraft instance into `<game_dir>\versions\<custom_name>\`
/// following PCL2's default version isolation and `PCL\Setup.ini` conventions.
/// All temporary downloads stay inside `downloads_temp_dir` (`<PCLR_ROOT>\PCLR\cache\downloads`).
pub async fn install_vanilla_version<F>(
    downloader: &Downloader,
    mirror: MirrorMode,
    game_dir: &Path,
    downloads_temp_dir: &Path,
    version: &ManifestVersion,
    custom_name: &str,
    on_progress: F,
) -> Result<PathBuf, MinecraftError>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    let ver_name = sanitize_version_name(custom_name)?;
    let ver_dir = game_dir.join("versions").join(&ver_name);
    fs::create_dir_all(&ver_dir).await?;

    // Create PCL2-compatible isolated subdirectories by default
    for sub in ["mods", "saves", "shaderpacks", "resourcepacks", "config", "PCL"] {
        fs::create_dir_all(ver_dir.join(sub)).await?;
    }

    on_progress(DownloadProgress {
        stage: format!("正在获取 {ver_name} 版本元数据..."),
        completed_files: 0,
        total_files: 1,
        downloaded_bytes: 0,
        speed_bytes_per_sec: 0.0,
    });

    // 1. Download & persist version JSON
    let json_urls = rewrite_urls(&version.url, mirror);
    let raw_json = downloader.fetch_text(&json_urls).await?;
    let mut parsed_json: serde_json::Value = serde_json::from_str(&raw_json)?;
    if let Some(obj) = parsed_json.as_object_mut() {
        obj.insert("id".to_string(), serde_json::Value::String(ver_name.clone()));
    }
    let json_dest = ver_dir.join(format!("{ver_name}.json"));
    fs::write(&json_dest, serde_json::to_string_pretty(&parsed_json)?).await?;

    // Write PCL2-compatible Setup.ini (force version isolation = 1)
    let ini_path = ver_dir.join("PCL").join("Setup.ini");
    let mut ini = PclIni::load(&ini_path).unwrap_or_default();
    ini.set("VersionArgumentIndie", "1");
    fs::write(&ini_path, ini.serialize()).await?;

    // 2. Collect Client JAR + Libraries
    let mut tasks = Vec::new();
    let client_dl = parsed_json
        .pointer("/downloads/client")
        .ok_or(MinecraftError::MissingField("downloads.client"))?;
    let client_url = client_dl
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or(MinecraftError::MissingField("downloads.client.url"))?;
    tasks.push(DownloadTask {
        urls: rewrite_urls(client_url, mirror),
        dest: ver_dir.join(format!("{ver_name}.jar")),
        sha1: client_dl.get("sha1").and_then(|v| v.as_str()).map(str::to_string),
        expected_size: client_dl.get("size").and_then(|v| v.as_u64()),
    });

    let libs_root = game_dir.join("libraries");
    if let Some(libs) = parsed_json.get("libraries").and_then(|v| v.as_array()) {
        for lib in libs {
            if !library_rules_allow_current_os(lib) {
                continue;
            }
            if let Some(artifact) = lib.pointer("/downloads/artifact") {
                push_artifact_task(&mut tasks, artifact, &libs_root, mirror);
            }
            // Legacy natives classifier for Windows/macOS/Linux
            if let Some(native_key) = lib
                .pointer(&format!("/natives/{}", current_os_name()))
                .and_then(|v| v.as_str())
            {
                let resolved_key = native_key.replace("${arch}", "64");
                if let Some(classifier) = lib.pointer(&format!("/downloads/classifiers/{resolved_key}")) {
                    push_artifact_task(&mut tasks, classifier, &libs_root, mirror);
                }
            }
        }
    }

    // 3. Download Asset Index & collect Asset objects
    if let Some(asset_index) = parsed_json.get("assetIndex")
        && let (Some(idx_id), Some(idx_url)) = (
            asset_index.get("id").and_then(|v| v.as_str()),
            asset_index.get("url").and_then(|v| v.as_str()),
        )
    {
        on_progress(DownloadProgress {
            stage: format!("正在获取资源索引 ({idx_id})..."),
            completed_files: 0,
            total_files: 1,
            downloaded_bytes: 0,
            speed_bytes_per_sec: 0.0,
        });

        let idx_raw = downloader.fetch_text(&rewrite_urls(idx_url, mirror)).await?;
        let idx_dir = game_dir.join("assets").join("indexes");
        fs::create_dir_all(&idx_dir).await?;
        fs::write(idx_dir.join(format!("{idx_id}.json")), &idx_raw).await?;

        #[derive(Deserialize)]
        struct AssetIndexFile {
            objects: HashMap<String, AssetObject>,
        }
        #[derive(Deserialize)]
        struct AssetObject {
            hash: String,
            size: u64,
        }

        if let Ok(parsed_idx) = serde_json::from_str::<AssetIndexFile>(&idx_raw) {
            let objects_dir = game_dir.join("assets").join("objects");
            for obj in parsed_idx.objects.into_values() {
                if obj.hash.len() >= 2 {
                    let prefix = &obj.hash[..2];
                    let official = format!(
                        "https://resources.download.minecraft.net/{prefix}/{}",
                        obj.hash
                    );
                    tasks.push(DownloadTask {
                        urls: rewrite_urls(&official, mirror),
                        dest: objects_dir.join(prefix).join(&obj.hash),
                        sha1: Some(obj.hash),
                        expected_size: Some(obj.size),
                    });
                }
            }
        }
    }

    // 4. Execute concurrent download batch (16 parallel streams, SHA1 verified)
    downloader
        .download_batch(
            format!("正在安装 {ver_name}"),
            tasks,
            downloads_temp_dir,
            16,
            on_progress,
        )
        .await?;

    Ok(ver_dir)
}

fn push_artifact_task(
    tasks: &mut Vec<DownloadTask>,
    artifact: &serde_json::Value,
    libs_root: &Path,
    mirror: MirrorMode,
) {
    let Some(path) = artifact.get("path").and_then(|v| v.as_str()) else {
        return;
    };
    let Some(url) = artifact.get("url").and_then(|v| v.as_str()) else {
        return;
    };
    if url.is_empty() {
        return;
    }
    let mut dest = libs_root.to_path_buf();
    for seg in path.split('/') {
        if !seg.is_empty() {
            dest.push(seg);
        }
    }
    tasks.push(DownloadTask {
        urls: rewrite_urls(url, mirror),
        dest,
        sha1: artifact.get("sha1").and_then(|v| v.as_str()).map(str::to_string),
        expected_size: artifact.get("size").and_then(|v| v.as_u64()),
    });
}

fn current_os_name() -> &'static str {
    #[cfg(windows)]
    {
        "windows"
    }
    #[cfg(target_os = "macos")]
    {
        "osx"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "linux"
    }
}

pub fn library_rules_allow_current_os(lib: &serde_json::Value) -> bool {
    let Some(rules) = lib.get("rules").and_then(|v| v.as_array()) else {
        return true;
    };
    let os_name = current_os_name();
    let is_arm64 = cfg!(target_arch = "aarch64");
    let is_x86_32 = cfg!(target_arch = "x86");
    let mut allowed = false;
    for rule in rules {
        let action = rule.get("action").and_then(|v| v.as_str()).unwrap_or("allow");
        let os_match = match rule.pointer("/os/name").and_then(|v| v.as_str()) {
            Some(name) => name == os_name,
            None => true,
        };
        let arch_match = match rule.pointer("/os/arch").and_then(|v| v.as_str()) {
            Some("x86") => is_x86_32,
            Some("arm64") | Some("aarch64") => is_arm64,
            Some("x86_64") | Some("amd64") | Some("x64") => !is_arm64 && !is_x86_32,
            _ => true,
        };
        if os_match && arch_match {
            allowed = action == "allow";
        }
    }
    allowed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_chinese_and_new_version_names() {
        assert_eq!(
            sanitize_version_name("1.20.1-Fabric 0.17.2（平方）").unwrap(),
            "1.20.1-Fabric 0.17.2（平方）"
        );
        assert_eq!(
            sanitize_version_name("26.2-Fabric 0.19.5").unwrap(),
            "26.2-Fabric 0.19.5"
        );
        assert!(sanitize_version_name("bad/name").is_err());
    }

    #[test]
    fn evaluates_mojang_os_rules() {
        let osx_only: serde_json::Value = serde_json::json!({
            "rules": [{ "action": "allow", "os": { "name": "osx" } }]
        });
        #[cfg(windows)]
        assert!(!library_rules_allow_current_os(&osx_only));

        let disallow_osx: serde_json::Value = serde_json::json!({
            "rules": [
                { "action": "allow" },
                { "action": "disallow", "os": { "name": "osx" } }
            ]
        });
        #[cfg(windows)]
        assert!(library_rules_allow_current_os(&disallow_osx));
    }
}
