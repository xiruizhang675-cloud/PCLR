use pclr_download::{DownloadError, DownloadProgress, DownloadTask, Downloader};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;

const MODRINTH_API: &str = "https://api.modrinth.com/v2";

#[derive(Debug, Error)]
pub enum ResourceError {
    #[error("网络请求失败: {0}")]
    Http(#[from] reqwest::Error),
    #[error("下载失败: {0}")]
    Download(#[from] DownloadError),
    #[error("数据解析失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("未找到适配当前游戏版本 ({mc_version}) 的可下载文件")]
    NoCompatibleFile { mc_version: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    Mod,
    Shader,
    ResourcePack,
}

impl ResourceKind {
    pub fn modrinth_project_type(&self) -> &'static str {
        match self {
            Self::Mod => "mod",
            Self::Shader => "shader",
            Self::ResourcePack => "resourcepack",
        }
    }

    pub fn target_subdir(&self) -> &'static str {
        match self {
            Self::Mod => "mods",
            Self::Shader => "shaderpacks",
            Self::ResourcePack => "resourcepacks",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Mod => "模组",
            Self::Shader => "光影",
            Self::ResourcePack => "资源包",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceSearchHit {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub downloads: u64,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub latest_version: String,
}

impl ResourceSearchHit {
    pub fn downloads_display(&self) -> String {
        if self.downloads >= 1_000_000 {
            format!("{:.1}M 次下载", self.downloads as f64 / 1_000_000.0)
        } else if self.downloads >= 1_000 {
            format!("{:.1}K 次下载", self.downloads as f64 / 1_000.0)
        } else {
            format!("{} 次下载", self.downloads)
        }
    }
}

fn modrinth_client() -> Result<reqwest::Client, ResourceError> {
    Ok(reqwest::Client::builder()
        .user_agent("PCLR/0.1 (Plain Craft Launcher Rust; https://github.com)")
        .timeout(Duration::from_secs(20))
        .build()?)
}

/// Searches Modrinth for Mods, Shaders, or Resource Packs with optional MC version & loader filters.
pub async fn search_modrinth(
    kind: ResourceKind,
    query: &str,
    mc_version_filter: Option<&str>,
    loader_filter: Option<&str>,
    limit: usize,
) -> Result<Vec<ResourceSearchHit>, ResourceError> {
    let client = modrinth_client()?;

    let mut facets: Vec<Vec<String>> = vec![vec![format!(
        "project_type:{}",
        kind.modrinth_project_type()
    )]];

    if let Some(mc) = mc_version_filter.map(str::trim).filter(|s| !s.is_empty()) {
        facets.push(vec![format!("versions:{mc}")]);
    }

    if kind == ResourceKind::Mod
        && let Some(loader) = loader_filter.and_then(normalize_modrinth_loader)
    {
        facets.push(vec![format!("categories:{loader}")]);
    }

    let facets_json = serde_json::to_string(&facets)?;

    #[derive(Deserialize)]
    struct SearchResponse {
        hits: Vec<ResourceSearchHit>,
    }

    let resp: SearchResponse = client
        .get(format!("{MODRINTH_API}/search"))
        .query(&[
            ("query", query.trim()),
            ("facets", facets_json.as_str()),
            ("limit", &limit.clamp(1, 40).to_string()),
            ("index", if query.trim().is_empty() { "downloads" } else { "relevance" }),
        ])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    Ok(resp.hits)
}

/// Resolves the best compatible Modrinth file for the active instance (MC version + loader)
/// and downloads it directly into the isolated `<instance_root>/<mods|shaderpacks|resourcepacks>/` folder.
pub async fn download_modrinth_project<F>(
    downloader: &Downloader,
    project_id: &str,
    kind: ResourceKind,
    mc_version: Option<&str>,
    loader: Option<&str>,
    instance_root: &Path,
    temp_dir: &Path,
    on_progress: F,
) -> Result<PathBuf, ResourceError>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    let client = modrinth_client()?;

    let mut req = client.get(format!("{MODRINTH_API}/project/{project_id}/version"));
    let mut params: Vec<(&str, String)> = Vec::new();
    if let Some(mc) = mc_version.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(("game_versions", serde_json::to_string(&[mc])?));
    }
    if kind == ResourceKind::Mod
        && let Some(l) = loader.and_then(normalize_modrinth_loader)
    {
        params.push(("loaders", serde_json::to_string(&[l])?));
    }
    if !params.is_empty() {
        req = req.query(&params);
    }

    #[derive(Deserialize)]
    struct ModrinthVersion {
        version_number: String,
        files: Vec<ModrinthFile>,
    }
    #[derive(Deserialize)]
    struct ModrinthFile {
        url: String,
        filename: String,
        primary: bool,
        size: u64,
        hashes: ModrinthHashes,
    }
    #[derive(Deserialize)]
    struct ModrinthHashes {
        sha1: Option<String>,
    }

    let mut versions: Vec<ModrinthVersion> = req.send().await?.error_for_status()?.json().await?;

    // If strict filter returned empty (e.g. Shaders or Resource Packs work across minor versions), retry unfiltered
    if versions.is_empty() && !params.is_empty() {
        versions = client
            .get(format!("{MODRINTH_API}/project/{project_id}/version"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
    }

    let best_ver = versions.into_iter().next().ok_or_else(|| {
        ResourceError::NoCompatibleFile {
            mc_version: mc_version.unwrap_or("任意版本").to_string(),
        }
    })?;

    let chosen_file = best_ver
        .files
        .iter()
        .find(|f| f.primary)
        .or_else(|| best_ver.files.first())
        .ok_or_else(|| ResourceError::NoCompatibleFile {
            mc_version: mc_version.unwrap_or("任意版本").to_string(),
        })?;

    let dest_dir = instance_root.join(kind.target_subdir());
    let dest = dest_dir.join(&chosen_file.filename);
    let task = DownloadTask {
        urls: vec![chosen_file.url.clone()],
        dest: dest.clone(),
        sha1: chosen_file.hashes.sha1.clone(),
        expected_size: Some(chosen_file.size),
    };

    downloader
        .download_batch(
            format!("下载{} {} ({})", kind.label(), chosen_file.filename, best_ver.version_number),
            vec![task],
            temp_dir,
            1,
            on_progress,
        )
        .await?;

    Ok(dest)
}

fn normalize_modrinth_loader(loader: &str) -> Option<&'static str> {
    match loader.trim().to_ascii_lowercase().as_str() {
        "fabric" => Some("fabric"),
        "neoforge" => Some("neoforge"),
        "forge" => Some("forge"),
        "quilt" => Some("quilt"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_resource_kinds_to_pcl2_isolated_folders() {
        assert_eq!(ResourceKind::Mod.target_subdir(), "mods");
        assert_eq!(ResourceKind::Shader.target_subdir(), "shaderpacks");
        assert_eq!(ResourceKind::ResourcePack.target_subdir(), "resourcepacks");
        assert_eq!(normalize_modrinth_loader("NeoForge"), Some("neoforge"));
        assert_eq!(normalize_modrinth_loader("原版"), None);
    }
}
