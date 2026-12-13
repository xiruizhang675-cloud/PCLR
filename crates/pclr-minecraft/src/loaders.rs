use crate::launcher::maven_name_to_rel_path;
use crate::{ManifestVersion, MinecraftError, install_vanilla_version, sanitize_version_name};
use pclr_download::{DownloadProgress, DownloadTask, Downloader, MirrorMode, rewrite_urls};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FabricEntry {
    pub version: String,
    pub stable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgeEntry {
    pub version: String,
    pub build: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeoForgeEntry {
    pub version: String,
    pub installer_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptiFineEntry {
    pub optifine_type: String,
    pub patch: String,
    pub filename: String,
}

impl OptiFineEntry {
    pub fn display_version(&self) -> String {
        if self.optifine_type.ends_with(&self.patch) {
            self.optifine_type.clone()
        } else {
            format!("{}_{}", self.optifine_type, self.patch)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AvailableLoaders {
    pub mc_version: String,
    pub fabric: Vec<FabricEntry>,
    pub neoforge: Vec<NeoForgeEntry>,
    pub forge: Vec<ForgeEntry>,
    pub optifine: Vec<OptiFineEntry>,
}

#[derive(Debug, Clone)]
pub enum LoaderSelection {
    Vanilla,
    Fabric { loader_version: String },
    NeoForge { version: String, installer_path: String },
    Forge { version: String },
    OptiFine { optifine_type: String, patch: String },
}

/// Fetches all 4 third-party loader lists (Fabric / NeoForge / Forge / OptiFine) concurrently.
pub async fn fetch_available_loaders(
    downloader: &Downloader,
    mirror: MirrorMode,
    mc_version: &str,
) -> AvailableLoaders {
    let (fabric, neoforge, forge, optifine) = tokio::join!(
        fetch_fabric_list(downloader, mirror, mc_version),
        fetch_neoforge_list(downloader, mc_version),
        fetch_forge_list(downloader, mc_version),
        fetch_optifine_list(downloader, mc_version),
    );

    AvailableLoaders {
        mc_version: mc_version.to_string(),
        fabric,
        neoforge,
        forge,
        optifine,
    }
}

async fn fetch_fabric_list(
    downloader: &Downloader,
    mirror: MirrorMode,
    mc_version: &str,
) -> Vec<FabricEntry> {
    let official = format!("https://meta.fabricmc.net/v2/versions/loader/{mc_version}");
    let urls = rewrite_urls(&official, mirror);
    let Ok(raw) = downloader.fetch_text(&urls).await else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return Vec::new();
    };
    arr.into_iter()
        .filter_map(|item| {
            let ver = item.pointer("/loader/version")?.as_str()?.to_string();
            let stable = item
                .pointer("/loader/stable")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            Some(FabricEntry {
                version: ver,
                stable,
            })
        })
        .take(20)
        .collect()
}

async fn fetch_neoforge_list(downloader: &Downloader, mc_version: &str) -> Vec<NeoForgeEntry> {
    let urls = vec![format!(
        "https://bmclapi2.bangbang93.com/neoforge/list/{mc_version}"
    )];
    let Ok(raw) = downloader.fetch_text(&urls).await else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return Vec::new();
    };
    let mut items: Vec<NeoForgeEntry> = arr
        .into_iter()
        .filter_map(|item| {
            let version = item.get("version")?.as_str()?.to_string();
            let installer_path = item.get("installerPath")?.as_str()?.to_string();
            Some(NeoForgeEntry {
                version,
                installer_path,
            })
        })
        .collect();
    items.reverse();
    items.truncate(20);
    items
}

async fn fetch_forge_list(downloader: &Downloader, mc_version: &str) -> Vec<ForgeEntry> {
    let urls = vec![format!(
        "https://bmclapi2.bangbang93.com/forge/minecraft/{mc_version}"
    )];
    let Ok(raw) = downloader.fetch_text(&urls).await else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return Vec::new();
    };
    let mut items: Vec<ForgeEntry> = arr
        .into_iter()
        .filter_map(|item| {
            let version = item.get("version")?.as_str()?.to_string();
            let build = item.get("build").and_then(|v| v.as_u64()).unwrap_or(0);
            Some(ForgeEntry { version, build })
        })
        .collect();
    items.sort_by(|a, b| b.build.cmp(&a.build));
    items.truncate(20);
    items
}

async fn fetch_optifine_list(downloader: &Downloader, mc_version: &str) -> Vec<OptiFineEntry> {
    let urls = vec![format!(
        "https://bmclapi2.bangbang93.com/optifine/{mc_version}"
    )];
    let Ok(raw) = downloader.fetch_text(&urls).await else {
        return Vec::new();
    };
    let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return Vec::new();
    };
    let mut items: Vec<OptiFineEntry> = arr
        .into_iter()
        .filter_map(|item| {
            let optifine_type = item.get("type")?.as_str()?.to_string();
            let patch = item.get("patch")?.as_str()?.to_string();
            let filename = item
                .get("filename")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(OptiFineEntry {
                optifine_type,
                patch,
                filename,
            })
        })
        .collect();
    items.reverse();
    items.truncate(20);
    items
}

/// PCL2-style one-stop installer: installs vanilla core + selected third-party loader
/// strictly inside `<game_dir>` with temp files in `downloads_temp_dir` / `pclr_tmp_dir`.
#[allow(clippy::too_many_arguments)]
pub async fn install_version_with_loader<F>(
    downloader: &Downloader,
    mirror: MirrorMode,
    game_dir: &Path,
    downloads_temp_dir: &Path,
    pclr_tmp_dir: &Path,
    java_exe: Option<&Path>,
    version: &ManifestVersion,
    custom_name: &str,
    loader: &LoaderSelection,
    on_progress: F,
) -> Result<PathBuf, MinecraftError>
where
    F: Fn(DownloadProgress) + Send + Sync + Clone + 'static,
{
    let ver_name = sanitize_version_name(custom_name)?;

    // 1. Install complete vanilla core into `<game_dir>\versions\<ver_name>\`
    let ver_dir = install_vanilla_version(
        downloader,
        mirror,
        game_dir,
        downloads_temp_dir,
        version,
        &ver_name,
        on_progress.clone(),
    )
    .await?;

    // 2. Apply selected third-party loader
    match loader {
        LoaderSelection::Vanilla => Ok(ver_dir),
        LoaderSelection::Fabric { loader_version } => {
            apply_fabric_overlay(
                downloader,
                mirror,
                game_dir,
                downloads_temp_dir,
                &ver_dir,
                &ver_name,
                &version.id,
                loader_version,
                on_progress,
            )
            .await?;
            Ok(ver_dir)
        }
        LoaderSelection::OptiFine {
            optifine_type,
            patch,
        } => {
            let java = java_exe.ok_or_else(|| {
                MinecraftError::LoaderInstall("安装 OptiFine 需要本机 Java 运行时以执行补丁打包".into())
            })?;
            apply_optifine_overlay(
                downloader,
                game_dir,
                downloads_temp_dir,
                pclr_tmp_dir,
                java,
                &ver_dir,
                &ver_name,
                &version.id,
                optifine_type,
                patch,
                on_progress,
            )
            .await?;
            Ok(ver_dir)
        }
        LoaderSelection::NeoForge {
            version: nf_ver,
            installer_path,
        } => {
            let java = java_exe.ok_or_else(|| {
                MinecraftError::LoaderInstall("安装 NeoForge 需要本机 Java 运行时".into())
            })?;
            let installer_urls = vec![
                format!("https://bmclapi2.bangbang93.com{installer_path}"),
                format!(
                    "https://maven.neoforged.net/releases/net/neoforged/neoforge/{nf_ver}/neoforge-{nf_ver}-installer.jar"
                ),
            ];
            run_forge_like_installer(
                downloader,
                game_dir,
                downloads_temp_dir,
                pclr_tmp_dir,
                java,
                &ver_dir,
                &ver_name,
                &format!("NeoForge {nf_ver}"),
                installer_urls,
                on_progress,
            )
            .await?;
            Ok(ver_dir)
        }
        LoaderSelection::Forge { version: fg_ver } => {
            let java = java_exe.ok_or_else(|| {
                MinecraftError::LoaderInstall("安装 Forge 需要本机 Java 运行时".into())
            })?;
            let mc = &version.id;
            let installer_urls = vec![
                format!(
                    "https://bmclapi2.bangbang93.com/forge/download?mcversion={mc}&version={fg_ver}&category=installer&format=jar"
                ),
                format!(
                    "https://maven.minecraftforge.net/net/minecraftforge/forge/{mc}-{fg_ver}/forge-{mc}-{fg_ver}-installer.jar"
                ),
            ];
            run_forge_like_installer(
                downloader,
                game_dir,
                downloads_temp_dir,
                pclr_tmp_dir,
                java,
                &ver_dir,
                &ver_name,
                &format!("Forge {fg_ver}"),
                installer_urls,
                on_progress,
            )
            .await?;
            Ok(ver_dir)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_fabric_overlay<F>(
    downloader: &Downloader,
    mirror: MirrorMode,
    game_dir: &Path,
    downloads_temp_dir: &Path,
    ver_dir: &Path,
    ver_name: &str,
    mc_version: &str,
    loader_version: &str,
    on_progress: F,
) -> Result<(), MinecraftError>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    on_progress(DownloadProgress {
        stage: format!("正在获取 Fabric {loader_version} 配置..."),
        completed_files: 0,
        total_files: 1,
        downloaded_bytes: 0,
        speed_bytes_per_sec: 0.0,
    });

    let official_profile = format!(
        "https://meta.fabricmc.net/v2/versions/loader/{mc_version}/{loader_version}/profile/json"
    );
    let profile_raw = downloader
        .fetch_text(&rewrite_urls(&official_profile, mirror))
        .await?;
    let fabric_json: serde_json::Value = serde_json::from_str(&profile_raw)?;

    let json_path = ver_dir.join(format!("{ver_name}.json"));
    let mut merged: serde_json::Value =
        serde_json::from_str(&tokio::fs::read_to_string(&json_path).await?)?;

    // Merge Fabric mainClass, jvm/game args, and libraries onto vanilla JSON
    if let Some(mc) = fabric_json.get("mainClass").cloned()
        && let Some(obj) = merged.as_object_mut()
    {
        obj.insert("mainClass".to_string(), mc);
    }

    merge_argument_section(&mut merged, &fabric_json, "jvm");
    merge_argument_section(&mut merged, &fabric_json, "game");

    let mut fabric_tasks = Vec::new();
    let libs_root = game_dir.join("libraries");
    if let Some(f_libs) = fabric_json.get("libraries").and_then(|v| v.as_array()) {
        if let Some(base_libs) = merged.get_mut("libraries").and_then(|v| v.as_array_mut()) {
            // Prepend Fabric libraries so Fabric's newer ASM wins over vanilla
            let mut combined = f_libs.clone();
            combined.append(base_libs);
            *base_libs = combined;
        }
        for lib in f_libs {
            if let Some(name) = lib.get("name").and_then(|n| n.as_str())
                && let Some(rel) = maven_name_to_rel_path(name)
            {
                let base_url = lib
                    .get("url")
                    .and_then(|u| u.as_str())
                    .filter(|u| !u.is_empty())
                    .unwrap_or("https://maven.fabricmc.net/");
                let full_url = format!("{}/{}", base_url.trim_end_matches('/'), rel);
                let mut dest = libs_root.clone();
                for seg in rel.split('/') {
                    if !seg.is_empty() {
                        dest.push(seg);
                    }
                }
                fabric_tasks.push(DownloadTask {
                    urls: rewrite_urls(&full_url, mirror),
                    dest,
                    sha1: lib.get("sha1").and_then(|s| s.as_str()).map(str::to_string),
                    expected_size: lib.get("size").and_then(|n| n.as_u64()),
                });
            }
        }
    }

    tokio::fs::write(&json_path, serde_json::to_string_pretty(&merged)?).await?;

    if !fabric_tasks.is_empty() {
        downloader
            .download_batch(
                format!("正在下载 Fabric {loader_version} 依赖库"),
                fabric_tasks,
                downloads_temp_dir,
                12,
                on_progress,
            )
            .await?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn apply_optifine_overlay<F>(
    downloader: &Downloader,
    game_dir: &Path,
    downloads_temp_dir: &Path,
    pclr_tmp_dir: &Path,
    java_exe: &Path,
    ver_dir: &Path,
    ver_name: &str,
    mc_version: &str,
    optifine_type: &str,
    patch: &str,
    on_progress: F,
) -> Result<(), MinecraftError>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    let vanilla_jar = ver_dir.join(format!("{ver_name}.jar"));
    let (of_coord, lw_coord) = install_optifine_libraries_from_bmcl(
        downloader,
        game_dir,
        downloads_temp_dir,
        pclr_tmp_dir,
        java_exe,
        &vanilla_jar,
        mc_version,
        optifine_type,
        patch,
        on_progress,
    )
    .await?;

    // Merge OptiFine launchwrapper + tweaker into `<ver_name>.json`
    let json_path = ver_dir.join(format!("{ver_name}.json"));
    let mut merged: serde_json::Value =
        serde_json::from_str(&tokio::fs::read_to_string(&json_path).await?)?;

    if let Some(obj) = merged.as_object_mut() {
        obj.insert(
            "mainClass".to_string(),
            serde_json::Value::String("net.minecraft.launchwrapper.Launch".to_string()),
        );
    }

    let extra_game = serde_json::json!({
        "arguments": {
            "game": ["--tweakClass", "optifine.OptiFineTweaker"]
        }
    });
    merge_argument_section(&mut merged, &extra_game, "game");

    if let Some(base_libs) = merged.get_mut("libraries").and_then(|v| v.as_array_mut()) {
        let mut extra = vec![serde_json::json!({ "name": of_coord })];
        if let Some(lw) = lw_coord {
            extra.push(serde_json::json!({ "name": lw }));
        }
        extra.append(base_libs);
        *base_libs = extra;
    }

    tokio::fs::write(&json_path, serde_json::to_string_pretty(&merged)?).await?;
    Ok(())
}

/// Downloads OptiFine installer from BMCLAPI, extracts `launchwrapper-of` JAR, and runs
/// `optifine.Patcher` via Java to build `.minecraft/libraries/optifine/OptiFine/...jar`.
/// Also used by pre-launch auto-repair when migrating existing OptiFine versions!
#[allow(clippy::too_many_arguments)]
pub async fn install_optifine_libraries_from_bmcl<F>(
    downloader: &Downloader,
    game_dir: &Path,
    downloads_temp_dir: &Path,
    pclr_tmp_dir: &Path,
    java_exe: &Path,
    vanilla_jar: &Path,
    mc_version: &str,
    optifine_type: &str,
    patch: &str,
    on_progress: F,
) -> Result<(String, Option<String>), MinecraftError>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    let of_ver_id = if optifine_type.ends_with(patch) {
        format!("{mc_version}_{optifine_type}")
    } else {
        format!("{mc_version}_{optifine_type}_{patch}")
    };

    // BMCLAPI OptiFine download endpoint: /optifine/{mc}/{type}/{patch}
    // Note: type like `HD_U_I6` splits into `HD_U` + `I6` when patch matches suffix
    let (api_type, api_patch) = split_optifine_type_patch(optifine_type, patch);
    let installer_dest = downloads_temp_dir.join(format!("OptiFine_{of_ver_id}.jar"));
    let dl_urls = vec![
        format!("https://bmclapi2.bangbang93.com/optifine/{mc_version}/{api_type}/{api_patch}"),
        format!("https://bmclapi2.bangbang93.com/optifine/{mc_version}/{optifine_type}/{patch}"),
    ];

    downloader
        .download_batch(
            format!("正在从 BMCLAPI 下载 OptiFine {of_ver_id}"),
            vec![DownloadTask {
                urls: dl_urls,
                dest: installer_dest.clone(),
                sha1: None,
                expected_size: None,
            }],
            downloads_temp_dir,
            1,
            on_progress,
        )
        .await?;

    let libs_root = game_dir.join("libraries");
    let lw_coord = extract_launchwrapper_from_optifine(&installer_dest, &libs_root)?;

    let of_coord = format!("optifine:OptiFine:{of_ver_id}");
    let of_rel = maven_name_to_rel_path(&of_coord).ok_or_else(|| {
        MinecraftError::LoaderInstall("无法解析 OptiFine Maven 路径".into())
    })?;
    let mut patched_dest = libs_root.clone();
    for seg in of_rel.split('/') {
        if !seg.is_empty() {
            patched_dest.push(seg);
        }
    }
    if let Some(parent) = patched_dest.parent() {
        fs::create_dir_all(parent)?;
    }

    // Run `optifine.Patcher <vanilla.jar> <optifine_installer.jar> <patched_output.jar>`
    let java_bin = java_exe.to_path_buf();
    let installer_clone = installer_dest.clone();
    let vanilla_clone = vanilla_jar.to_path_buf();
    let patched_clone = patched_dest.clone();
    let tmp_clone = pclr_tmp_dir.to_path_buf();

    let status = tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(&java_bin);
        cmd.arg(format!("-Djava.io.tmpdir={}", tmp_clone.display()))
            .arg("-cp")
            .arg(&installer_clone)
            .arg("optifine.Patcher")
            .arg(&vanilla_clone)
            .arg(&installer_clone)
            .arg(&patched_clone);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.status()
    })
    .await
    .map_err(|e| MinecraftError::LoaderInstall(e.to_string()))??;

    let _ = fs::remove_file(&installer_dest);

    if !status.success() || !patched_dest.is_file() {
        return Err(MinecraftError::LoaderInstall(format!(
            "OptiFine Patcher 执行失败 (exit={:?})",
            status.code()
        )));
    }

    Ok((of_coord, lw_coord))
}

/// Attempts to auto-repair missing `optifine:OptiFine:<mc>_<type>_<patch>` libraries
/// during pre-launch (so migrated PCL2 OptiFine versions work without copying `libraries/`!).
pub async fn try_repair_missing_optifine<F>(
    downloader: &Downloader,
    game_dir: &Path,
    downloads_temp_dir: &Path,
    pclr_tmp_dir: &Path,
    java_exe: &Path,
    vanilla_jar: &Path,
    missing_paths: &[PathBuf],
    on_progress: F,
) -> Result<bool, MinecraftError>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    if !vanilla_jar.is_file() {
        return Ok(false);
    }
    for path in missing_paths {
        let s = path.to_string_lossy();
        if let Some(idx) = s.find("OptiFine-")
            && let Some(stem) = s[idx + "OptiFine-".len()..].strip_suffix(".jar")
            && let Some((mc, rest)) = stem.split_once('_')
        {
            // e.g. stem = "1.20.1_HD_U_I6" -> mc="1.20.1", rest="HD_U_I6" -> type="HD_U", patch="I6"
            let (of_type, patch) = match rest.rsplit_once('_') {
                Some((t, p)) => (t, p),
                None => (rest, ""),
            };
            install_optifine_libraries_from_bmcl(
                downloader,
                game_dir,
                downloads_temp_dir,
                pclr_tmp_dir,
                java_exe,
                vanilla_jar,
                mc,
                of_type,
                patch,
                on_progress,
            )
            .await?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn split_optifine_type_patch<'a>(of_type: &'a str, patch: &'a str) -> (&'a str, &'a str) {
    if of_type.starts_with("HD_U_") && !patch.is_empty() && !of_type.ends_with(patch) {
        return (of_type, patch);
    }
    if let Some(suffix) = of_type.strip_prefix("HD_U_")
        && (patch.is_empty() || patch == suffix)
    {
        return ("HD_U", suffix);
    }
    (of_type, patch)
}

fn extract_launchwrapper_from_optifine(
    installer_jar: &Path,
    libs_root: &Path,
) -> Result<Option<String>, MinecraftError> {
    let file = File::open(installer_jar)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| MinecraftError::LoaderInstall(format!("无法解压 OptiFine JAR: {e}")))?;

    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        let name = entry.name().to_string();
        if let Some(ver) = name
            .strip_prefix("launchwrapper-of-")
            .and_then(|s| s.strip_suffix(".jar"))
        {
            let dest = libs_root
                .join("optifine")
                .join("launchwrapper-of")
                .join(ver)
                .join(format!("launchwrapper-of-{ver}.jar"));
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out = File::create(&dest)?;
            std::io::copy(&mut entry, &mut out)?;
            return Ok(Some(format!("optifine:launchwrapper-of:{ver}")));
        }
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments)]
async fn run_forge_like_installer<F>(
    downloader: &Downloader,
    game_dir: &Path,
    downloads_temp_dir: &Path,
    pclr_tmp_dir: &Path,
    java_exe: &Path,
    ver_dir: &Path,
    ver_name: &str,
    label: &str,
    installer_urls: Vec<String>,
    on_progress: F,
) -> Result<(), MinecraftError>
where
    F: Fn(DownloadProgress) + Send + Sync + 'static,
{
    let safe_file = label.replace([' ', '/', '\\'], "_");
    let installer_jar = downloads_temp_dir.join(format!("{safe_file}_installer.jar"));

    downloader
        .download_batch(
            format!("正在下载 {label} 安装器"),
            vec![DownloadTask {
                urls: installer_urls,
                dest: installer_jar.clone(),
                sha1: None,
                expected_size: None,
            }],
            downloads_temp_dir,
            1,
            on_progress,
        )
        .await?;

    // Forge / NeoForge `--installClient` requires `<game_dir>/launcher_profiles.json`
    let profiles_path = game_dir.join("launcher_profiles.json");
    if !profiles_path.is_file() {
        tokio::fs::write(&profiles_path, r#"{"profiles":{}}"#).await?;
    }

    let versions_root = game_dir.join("versions");
    let before: HashSet<String> = fs::read_dir(&versions_root)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();

    let java_bin = java_exe.to_path_buf();
    let installer_clone = installer_jar.clone();
    let game_dir_clone = game_dir.to_path_buf();
    let tmp_clone = pclr_tmp_dir.to_path_buf();

    let status = tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(&java_bin);
        cmd.arg(format!("-Djava.io.tmpdir={}", tmp_clone.display()))
            .arg("-jar")
            .arg(&installer_clone)
            .arg("--installClient")
            .arg(&game_dir_clone);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        cmd.status()
    })
    .await
    .map_err(|e| MinecraftError::LoaderInstall(e.to_string()))??;

    let _ = fs::remove_file(&installer_jar);

    if !status.success() {
        return Err(MinecraftError::LoaderInstall(format!(
            "{label} 安装器执行失败 (exit={:?})",
            status.code()
        )));
    }

    // Locate newly generated Forge/NeoForge version JSON and merge into `<ver_name>.json`
    let created_dir = fs::read_dir(&versions_root)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if !before.contains(&name) && e.path().is_dir() {
                Some((name, e.path()))
            } else {
                None
            }
        })
        .next();

    if let Some((gen_name, gen_path)) = created_dir {
        let gen_json_path = gen_path.join(format!("{gen_name}.json"));
        if let Ok(gen_raw) = tokio::fs::read_to_string(&gen_json_path).await
            && let Ok(gen_json) = serde_json::from_str::<serde_json::Value>(&gen_raw)
        {
            let target_json_path = ver_dir.join(format!("{ver_name}.json"));
            let mut merged: serde_json::Value =
                serde_json::from_str(&tokio::fs::read_to_string(&target_json_path).await?)?;

            if let Some(mc) = gen_json.get("mainClass").cloned()
                && let Some(obj) = merged.as_object_mut()
            {
                obj.insert("mainClass".to_string(), mc);
            }
            merge_argument_section(&mut merged, &gen_json, "jvm");
            merge_argument_section(&mut merged, &gen_json, "game");
            if let Some(g_libs) = gen_json.get("libraries").and_then(|v| v.as_array())
                && let Some(base_libs) = merged.get_mut("libraries").and_then(|v| v.as_array_mut())
            {
                let mut combined = g_libs.clone();
                combined.append(base_libs);
                *base_libs = combined;
            }
            tokio::fs::write(&target_json_path, serde_json::to_string_pretty(&merged)?).await?;
            // Clean up duplicate un-isolated installer folder so `.minecraft/versions` stays spotless
            let _ = fs::remove_dir_all(&gen_path);
        }
    }

    Ok(())
}

fn merge_argument_section(
    target: &mut serde_json::Value,
    overlay: &serde_json::Value,
    section: &str,
) {
    let Some(extra) = overlay
        .pointer(&format!("/arguments/{section}"))
        .and_then(|v| v.as_array())
    else {
        return;
    };
    if target.get("arguments").is_none()
        && let Some(obj) = target.as_object_mut()
    {
        obj.insert("arguments".to_string(), serde_json::json!({}));
    }
    if let Some(args_obj) = target.get_mut("arguments").and_then(|v| v.as_object_mut()) {
        let entry = args_obj
            .entry(section.to_string())
            .or_insert_with(|| serde_json::json!([]));
        if let Some(arr) = entry.as_array_mut() {
            for item in extra {
                arr.push(item.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_optifine_type_and_patch_cleanly() {
        assert_eq!(split_optifine_type_patch("HD_U_I6", "I6"), ("HD_U", "I6"));
        assert_eq!(
            split_optifine_type_patch("HD_U_I6", "pre6"),
            ("HD_U_I6", "pre6")
        );
    }
}
