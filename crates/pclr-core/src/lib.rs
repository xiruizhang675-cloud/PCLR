use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoaderKind {
    Vanilla,
    Fabric,
    Forge,
    NeoForge,
    Quilt,
    OptiFine,
    Unknown,
}

impl LoaderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Vanilla => "原版",
            Self::Fabric => "Fabric",
            Self::Forge => "Forge",
            Self::NeoForge => "NeoForge",
            Self::Quilt => "Quilt",
            Self::OptiFine => "OptiFine",
            Self::Unknown => "未知",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionInfo {
    pub name: String,
    pub dir: PathBuf,
    pub mc_version: String,
    pub loader: LoaderKind,
    pub isolated: bool,
    pub starred: bool,
    pub custom_info: Option<String>,
    pub enabled_mods: usize,
    pub disabled_mods: usize,
    pub has_pcl_ini: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub game_dir: PathBuf,
    pub exists: bool,
    pub versions: Vec<VersionInfo>,
    pub scan_elapsed_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JavaRuntime {
    pub path: PathBuf,
    pub label: String,
    #[serde(default)]
    pub major_version: u32,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct MemoryMetrics {
    pub working_set_mb: f64,
    pub private_bytes_mb: f64,
}

/// Persistent portable configuration saved strictly at `<PCLR_ROOT>\PCLR\config.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PclrConfig {
    #[serde(default)]
    pub dark_mode: bool,
    #[serde(default)]
    pub seed_index: i32,
    #[serde(default = "default_true")]
    pub use_bmclapi: bool,
    #[serde(default = "default_memory_mb")]
    pub max_memory_mb: u32,
    #[serde(default)]
    pub pinned_hero_version: Option<String>,
    #[serde(default)]
    pub selected_account_id: Option<String>,
    #[serde(default)]
    pub launch_counts: HashMap<String, u32>,
    #[serde(default)]
    pub microsoft_client_id: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_memory_mb() -> u32 {
    4096
}

impl Default for PclrConfig {
    fn default() -> Self {
        Self {
            dark_mode: false,
            seed_index: 0,
            use_bmclapi: true,
            max_memory_mb: 4096,
            pinned_hero_version: None,
            selected_account_id: None,
            launch_counts: HashMap::new(),
            microsoft_client_id: None,
        }
    }
}

impl PclrConfig {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| toml::from_str::<Self>(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self).unwrap_or_default();
        std::fs::write(path, text)
    }

    pub fn record_launch(&mut self, version_name: &str) {
        *self.launch_counts.entry(version_name.to_string()).or_insert(0) += 1;
    }

    pub fn launch_count(&self, version_name: &str) -> u32 {
        self.launch_counts.get(version_name).copied().unwrap_or(0)
    }
}

/// Strictly self-contained portable directory layout rooted beside `PCLR.exe`.
/// Enforces the Absolute Directory Charter: root contains ONLY `.minecraft/`, `PCLR/`, and `PCLR.exe`.
/// PCLR never writes game assets, mods, downloads, caches, or configs to C:\Users\...\AppData.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PclrPaths {
    pub app_root: PathBuf,
    pub default_game_dir: PathBuf,
    pub versions_dir: PathBuf,
    pub data_dir: PathBuf,
    pub config_file: PathBuf,
    pub accounts_file: PathBuf,
    pub cache_dir: PathBuf,
    pub downloads_temp_dir: PathBuf,
    pub manifests_cache_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub tools_dir: PathBuf,
}

impl PclrPaths {
    pub fn from_root(app_root: PathBuf) -> Self {
        let default_game_dir = app_root.join(".minecraft");
        let versions_dir = default_game_dir.join("versions");
        let data_dir = app_root.join("PCLR");
        let config_file = data_dir.join("config.toml");
        let accounts_file = data_dir.join("accounts.dat");
        let cache_dir = data_dir.join("cache");
        let downloads_temp_dir = cache_dir.join("downloads");
        let manifests_cache_dir = cache_dir.join("manifests");
        let tmp_dir = cache_dir.join("tmp");
        let logs_dir = data_dir.join("logs");
        let runtime_dir = data_dir.join("runtime");
        let tools_dir = data_dir.join("tools");
        Self {
            app_root,
            default_game_dir,
            versions_dir,
            data_dir,
            config_file,
            accounts_file,
            cache_dir,
            downloads_temp_dir,
            manifests_cache_dir,
            tmp_dir,
            logs_dir,
            runtime_dir,
            tools_dir,
        }
    }
}
