use crate::{MinecraftError, library_rules_allow_current_os};
use pclr_download::{DownloadTask, MirrorMode, rewrite_urls};
use pclr_platform::decode_console_bytes;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::JoinHandle;

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub game_dir: PathBuf,
    pub version_name: String,
    pub isolated: bool,
    pub java_executable: PathBuf,
    pub max_memory_mb: u32,
    pub player_name: String,
    pub player_uuid: String,
    pub access_token: String,
    pub user_type: String,
    pub pclr_tmp_dir: PathBuf,
    pub log_file: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ResolvedVersion {
    pub main_class: String,
    pub required_java_major: u32,
    pub assets_index_id: String,
    pub assets_index_url: Option<String>,
    pub client_jar: PathBuf,
    pub classpath: Vec<PathBuf>,
    pub native_jars: Vec<PathBuf>,
    pub missing_downloads: Vec<DownloadTask>,
    pub missing_unresolved: Vec<PathBuf>,
    pub jvm_args_template: Vec<String>,
    pub game_args_template: Vec<String>,
    pub is_legacy_args: bool,
}

pub struct RunningGame {
    child: Child,
    out_thread: Option<JoinHandle<()>>,
    err_thread: Option<JoinHandle<()>>,
}

impl RunningGame {
    /// Waits for the Minecraft process to exit AND drains stdout/stderr log threads completely.
    pub fn wait(mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait()?;
        if let Some(h) = self.out_thread.take() {
            let _ = h.join();
        }
        if let Some(h) = self.err_thread.take() {
            let _ = h.join();
        }
        Ok(status)
    }
}

/// Resolves a Minecraft version JSON (handling `inheritsFrom` chains, PCL2-merged JSONs,
/// and HMCL/Prism `patches`) and identifies any missing libraries/client JARs for auto-repair.
pub fn resolve_version_launch_spec(
    game_dir: &Path,
    version_name: &str,
    mirror: MirrorMode,
) -> Result<ResolvedVersion, MinecraftError> {
    let raw_chain = load_version_chain(game_dir, version_name, 0)?;
    // Expand any `patches` array inside a JSON (used by HMCL / Prism / some PCL2 packs)
    let mut chain = Vec::new();
    for v in raw_chain {
        if let Some(patches) = v.get("patches").and_then(|p| p.as_array()) {
            // Later patches override earlier ones; put patches child-first
            for patch in patches.iter().rev() {
                chain.push(patch.clone());
            }
        }
        chain.push(v);
    }

    let main_class = chain
        .iter()
        .find_map(|v| v.get("mainClass").and_then(|s| s.as_str()))
        .ok_or(MinecraftError::MissingField("mainClass"))?
        .to_string();

    let required_java_major = chain
        .iter()
        .find_map(|v| v.pointer("/javaVersion/majorVersion").and_then(|n| n.as_u64()))
        .map(|n| n as u32)
        .unwrap_or_else(|| infer_java_major_from_version_name(version_name));

    let assets_index_id = chain
        .iter()
        .find_map(|v| {
            v.pointer("/assetIndex/id")
                .and_then(|s| s.as_str())
                .or_else(|| v.get("assets").and_then(|s| s.as_str()))
        })
        .unwrap_or("legacy")
        .to_string();

    let assets_index_url = chain
        .iter()
        .find_map(|v| v.pointer("/assetIndex/url").and_then(|s| s.as_str()))
        .map(str::to_string);

    let ver_dir = game_dir.join("versions").join(version_name);
    let mut client_jar = ver_dir.join(format!("{version_name}.jar"));
    if !client_jar.is_file() {
        for v in &chain {
            if let Some(jar_id) = v
                .get("jar")
                .and_then(|s| s.as_str())
                .or_else(|| v.get("inheritsFrom").and_then(|s| s.as_str()))
                .or_else(|| v.get("id").and_then(|s| s.as_str()))
            {
                let candidate = game_dir
                    .join("versions")
                    .join(jar_id)
                    .join(format!("{jar_id}.jar"));
                if candidate.is_file() {
                    client_jar = candidate;
                    break;
                }
            }
        }
    }

    let mut missing_downloads: Vec<DownloadTask> = Vec::new();
    let mut missing_unresolved: Vec<PathBuf> = Vec::new();
    let mut seen_missing: HashSet<PathBuf> = HashSet::new();

    if !client_jar.is_file() {
        if let Some(client_dl) = chain.iter().find_map(|v| v.pointer("/downloads/client"))
            && let Some(url) = client_dl.get("url").and_then(|u| u.as_str())
            && !url.is_empty()
        {
            if seen_missing.insert(client_jar.clone()) {
                missing_downloads.push(DownloadTask {
                    urls: rewrite_urls(url, mirror),
                    dest: client_jar.clone(),
                    sha1: client_dl.get("sha1").and_then(|s| s.as_str()).map(str::to_string),
                    expected_size: client_dl.get("size").and_then(|n| n.as_u64()),
                });
            }
        } else {
            missing_unresolved.push(client_jar.clone());
        }
    }

    // Merge libraries: child takes priority over parent by (group:artifact:classifier)
    let libs_root = game_dir.join("libraries");
    let mut seen_artifacts: HashSet<String> = HashSet::new();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    let mut classpath: Vec<PathBuf> = Vec::new();
    let mut native_jars: Vec<PathBuf> = Vec::new();

    for v in &chain {
        let Some(libs) = v.get("libraries").and_then(|a| a.as_array()) else {
            continue;
        };
        for lib in libs {
            if !library_rules_allow_current_os(lib) {
                continue;
            }
            if is_wrong_arch_native_lib(lib) {
                continue;
            }

            let dedup_key = lib
                .get("name")
                .and_then(|n| n.as_str())
                .map(maven_dedup_key);
            if let Some(ref key) = dedup_key
                && !seen_artifacts.insert(key.clone())
            {
                continue;
            }

            // Resolve main library JAR
            if let Some((jar_path, maybe_task)) =
                resolve_library_jar_and_task(lib, &libs_root, mirror)
            {
                if seen_paths.insert(jar_path.clone()) {
                    if jar_path.is_file() {
                        classpath.push(jar_path);
                    } else if let Some(task) = maybe_task {
                        if seen_missing.insert(task.dest.clone()) {
                            missing_downloads.push(task);
                        }
                        classpath.push(jar_path);
                    } else {
                        missing_unresolved.push(jar_path);
                    }
                }
            }

            // Resolve legacy natives classifier JAR for extraction
            if let Some((native_path, maybe_task)) =
                resolve_native_jar_and_task(lib, &libs_root, mirror)
            {
                if !native_path.is_file()
                    && let Some(task) = maybe_task
                    && seen_missing.insert(task.dest.clone())
                {
                    missing_downloads.push(task);
                }
                native_jars.push(native_path);
            }
        }
    }

    if seen_paths.insert(client_jar.clone()) {
        classpath.push(client_jar.clone());
    }

    // Merge arguments: parent first, then child
    let mut jvm_args_template = Vec::new();
    let mut game_args_template = Vec::new();
    let mut has_modern_args = false;

    for v in chain.iter().rev() {
        if let Some(args) = v.get("arguments") {
            has_modern_args = true;
            if let Some(jvm) = args.get("jvm").and_then(|a| a.as_array()) {
                collect_argument_list(jvm, &mut jvm_args_template);
            }
            if let Some(game) = args.get("game").and_then(|a| a.as_array()) {
                collect_argument_list(game, &mut game_args_template);
            }
        }
    }

    let is_legacy_args = !has_modern_args;
    if is_legacy_args {
        if let Some(legacy) = chain
            .iter()
            .find_map(|v| v.get("minecraftArguments").and_then(|s| s.as_str()))
        {
            game_args_template = legacy.split_whitespace().map(str::to_string).collect();
        }
    }

    Ok(ResolvedVersion {
        main_class,
        required_java_major,
        assets_index_id,
        assets_index_url,
        client_jar,
        classpath,
        native_jars,
        missing_downloads,
        missing_unresolved,
        jvm_args_template,
        game_args_template,
        is_legacy_args,
    })
}

/// Ensures `.minecraft/assets/indexes/<id>.json` and all referenced asset objects
/// (including `zh_cn.json`, `unifont` CJK font, sounds, and icons) exist locally.
/// Fast-skips already-present objects by file size; downloads only missing ones via BMCLAPI/Official.
pub async fn ensure_version_assets<F>(
    downloader: &pclr_download::Downloader,
    mirror: MirrorMode,
    game_dir: &Path,
    downloads_temp_dir: &Path,
    resolved: &ResolvedVersion,
    on_progress: F,
) -> Result<usize, MinecraftError>
where
    F: Fn(pclr_download::DownloadProgress) + Send + Sync + 'static,
{
    let idx_dir = game_dir.join("assets").join("indexes");
    let idx_path = idx_dir.join(format!("{}.json", resolved.assets_index_id));

    let raw_index = if idx_path.is_file() {
        tokio::fs::read_to_string(&idx_path).await?
    } else if let Some(ref url) = resolved.assets_index_url {
        let text = downloader.fetch_text(&rewrite_urls(url, mirror)).await?;
        tokio::fs::create_dir_all(&idx_dir).await?;
        tokio::fs::write(&idx_path, &text).await?;
        text
    } else {
        return Ok(0);
    };

    #[derive(serde::Deserialize)]
    struct AssetIndexFile {
        objects: HashMap<String, AssetObj>,
    }
    #[derive(serde::Deserialize)]
    struct AssetObj {
        hash: String,
        size: u64,
    }

    let parsed: AssetIndexFile = serde_json::from_str(&raw_index)?;
    let objects_dir = game_dir.join("assets").join("objects");
    let mut missing_tasks = Vec::new();
    let mut seen_hashes = HashSet::new();

    for obj in parsed.objects.into_values() {
        if obj.hash.len() < 2 || !seen_hashes.insert(obj.hash.clone()) {
            continue;
        }
        let prefix = &obj.hash[..2];
        let dest = objects_dir.join(prefix).join(&obj.hash);
        let ok = fs::metadata(&dest).is_ok_and(|m| m.is_file() && m.len() == obj.size);
        if !ok {
            let official = format!(
                "https://resources.download.minecraft.net/{prefix}/{}",
                obj.hash
            );
            missing_tasks.push(DownloadTask {
                urls: rewrite_urls(&official, mirror),
                dest,
                sha1: Some(obj.hash),
                expected_size: Some(obj.size),
            });
        }
    }

    let missing_count = missing_tasks.len();
    if missing_count > 0 {
        downloader
            .download_batch(
                "补全游戏资源与中文字体",
                missing_tasks,
                downloads_temp_dir,
                24,
                on_progress,
            )
            .await?;
    }

    Ok(missing_count)
}

/// Extracts legacy natives and spawns Minecraft cleanly with zero C-drive writes.
/// Decodes both UTF-8 and Windows GBK console output so error logs are never lost.
pub fn launch_minecraft<F>(
    opts: &LaunchOptions,
    resolved: &ResolvedVersion,
    on_log_line: F,
) -> Result<RunningGame, MinecraftError>
where
    F: Fn(String) + Send + Sync + 'static,
{
    let ver_dir = opts.game_dir.join("versions").join(&opts.version_name);
    let effective_game_dir = if opts.isolated {
        ver_dir.clone()
    } else {
        opts.game_dir.clone()
    };
    fs::create_dir_all(&effective_game_dir)?;
    fs::create_dir_all(&opts.pclr_tmp_dir)?;

    let natives_dir = ver_dir.join(format!("{}-natives", opts.version_name));
    fs::create_dir_all(&natives_dir)?;
    extract_natives(&resolved.native_jars, &natives_dir)?;

    let cp_sep = if cfg!(windows) { ";" } else { ":" };
    let existing_cp: Vec<String> = resolved
        .classpath
        .iter()
        .filter(|p| p.is_file())
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let classpath_str = existing_cp.join(cp_sep);

    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("auth_player_name", opts.player_name.clone());
    vars.insert("version_name", opts.version_name.clone());
    vars.insert(
        "game_directory",
        effective_game_dir.to_string_lossy().into_owned(),
    );
    vars.insert(
        "assets_root",
        opts.game_dir.join("assets").to_string_lossy().into_owned(),
    );
    vars.insert(
        "game_assets",
        opts.game_dir.join("assets").to_string_lossy().into_owned(),
    );
    vars.insert("assets_index_name", resolved.assets_index_id.clone());
    vars.insert("auth_uuid", opts.player_uuid.clone());
    vars.insert("auth_access_token", opts.access_token.clone());
    vars.insert("user_type", opts.user_type.clone());
    vars.insert("version_type", "PCLR 0.1".to_string());
    vars.insert("user_properties", "{}".to_string());
    vars.insert(
        "natives_directory",
        natives_dir.to_string_lossy().into_owned(),
    );
    vars.insert("launcher_name", "PCLR".to_string());
    vars.insert("launcher_version", "0.1.0".to_string());
    vars.insert("classpath", classpath_str);
    vars.insert("classpath_separator", cp_sep.to_string());
    vars.insert(
        "library_directory",
        opts.game_dir.join("libraries").to_string_lossy().into_owned(),
    );
    vars.insert("clientid", "0".to_string());
    vars.insert("auth_xuid", "0".to_string());

    let mut final_args: Vec<String> = vec![
        "-XX:+UseG1GC".into(),
        "-Xms512M".into(),
        format!("-Xmx{}M", opts.max_memory_mb.max(512)),
        format!("-Djava.io.tmpdir={}", opts.pclr_tmp_dir.display()),
        "-Dminecraft.launcher.brand=PCLR".into(),
        "-Dminecraft.launcher.version=0.1.0".into(),
        "-Dfile.encoding=UTF-8".into(),
        "-Dsun.stdout.encoding=UTF-8".into(),
        "-Dsun.stderr.encoding=UTF-8".into(),
    ];

    if resolved.jvm_args_template.is_empty() {
        final_args.push(format!("-Djava.library.path={}", natives_dir.display()));
        final_args.push("-cp".into());
        final_args.push(vars["classpath"].clone());
    } else {
        let mut has_cp = false;
        for tpl in &resolved.jvm_args_template {
            let expanded = substitute_vars(tpl, &vars);
            if expanded == "-cp" || expanded == "-classpath" {
                has_cp = true;
            }
            final_args.push(expanded);
        }
        if !has_cp {
            final_args.push("-cp".into());
            final_args.push(vars["classpath"].clone());
        }
    }

    final_args.push(resolved.main_class.clone());

    for tpl in &resolved.game_args_template {
        final_args.push(substitute_vars(tpl, &vars));
    }

    let java_bin = resolve_console_java_sibling(&opts.java_executable);

    if let Some(parent) = opts.log_file.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let log_writer = std::sync::Arc::new(std::sync::Mutex::new(
        File::create(&opts.log_file).ok(),
    ));
    let cb = std::sync::Arc::new(on_log_line);

    let emit = |line: String| {
        if let Ok(mut guard) = log_writer.lock()
            && let Some(ref mut f) = *guard
        {
            let _ = writeln!(f, "{line}");
        }
        cb(line);
    };

    emit(format!(
        "[PCLR] Java: {} | MainClass: {} | Classpath JARs: {} (未找到: {})",
        java_bin.display(),
        resolved.main_class,
        existing_cp.len(),
        resolved.missing_unresolved.len()
    ));
    if !resolved.client_jar.is_file() {
        emit(format!(
            "[PCLR][WARN] 客户端主 JAR 缺失: {}",
            resolved.client_jar.display()
        ));
    }
    for miss in resolved.missing_unresolved.iter().take(5) {
        emit(format!("[PCLR][WARN] 缺失依赖文件: {}", miss.display()));
    }

    let mut cmd = Command::new(&java_bin);
    cmd.args(&final_args)
        .current_dir(&effective_game_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let out_thread = stdout.map(|out| {
        let cb = cb.clone();
        let writer = log_writer.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(out);
            let mut raw = Vec::with_capacity(512);
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = decode_console_bytes(&raw)
                            .trim_end_matches(['\r', '\n'])
                            .to_string();
                        if let Ok(mut guard) = writer.lock()
                            && let Some(ref mut f) = *guard
                        {
                            let _ = writeln!(f, "{line}");
                        }
                        cb(line);
                    }
                    Err(_) => break,
                }
            }
        })
    });

    let err_thread = stderr.map(|err| {
        let cb = cb.clone();
        let writer = log_writer.clone();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(err);
            let mut raw = Vec::with_capacity(512);
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = decode_console_bytes(&raw)
                            .trim_end_matches(['\r', '\n'])
                            .to_string();
                        let prefixed = format!("[ERR] {line}");
                        if let Ok(mut guard) = writer.lock()
                            && let Some(ref mut f) = *guard
                        {
                            let _ = writeln!(f, "{prefixed}");
                        }
                        cb(prefixed);
                    }
                    Err(_) => break,
                }
            }
        })
    });

    Ok(RunningGame {
        child,
        out_thread,
        err_thread,
    })
}

fn is_wrong_arch_native_lib(lib: &serde_json::Value) -> bool {
    let Some(name) = lib.get("name").and_then(|v| v.as_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if cfg!(all(windows, target_arch = "x86_64")) {
        return lower.contains("natives-windows-arm64")
            || lower.contains("natives-windows-x86")
            || lower.contains("natives-linux")
            || lower.contains("natives-macos")
            || lower.contains("natives-osx");
    }
    false
}

fn resolve_console_java_sibling(java_exe: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if java_exe
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("javaw.exe"))
        {
            let sibling = java_exe.with_file_name("java.exe");
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    java_exe.to_path_buf()
}

fn load_version_chain(
    game_dir: &Path,
    version_name: &str,
    depth: u8,
) -> Result<Vec<serde_json::Value>, MinecraftError> {
    if depth > 5 {
        return Ok(Vec::new());
    }
    let json_path = game_dir
        .join("versions")
        .join(version_name)
        .join(format!("{version_name}.json"));
    let raw = fs::read_to_string(&json_path)?;
    let val: serde_json::Value = serde_json::from_str(&raw)?;
    let parent_name = val
        .get("inheritsFrom")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let mut chain = vec![val];
    if let Some(parent) = parent_name
        && parent != version_name
        && let Ok(mut parent_chain) = load_version_chain(game_dir, &parent, depth + 1)
    {
        chain.append(&mut parent_chain);
    }
    Ok(chain)
}

fn resolve_library_jar_and_task(
    lib: &serde_json::Value,
    libs_root: &Path,
    mirror: MirrorMode,
) -> Option<(PathBuf, Option<DownloadTask>)> {
    if let Some(artifact) = lib.pointer("/downloads/artifact")
        && let Some(rel) = artifact.get("path").and_then(|v| v.as_str())
    {
        let dest = join_slash_path(libs_root, rel);
        let task = artifact
            .get("url")
            .and_then(|u| u.as_str())
            .filter(|u| !u.is_empty())
            .map(|url| DownloadTask {
                urls: rewrite_urls(url, mirror),
                dest: dest.clone(),
                sha1: artifact.get("sha1").and_then(|s| s.as_str()).map(str::to_string),
                expected_size: artifact.get("size").and_then(|n| n.as_u64()),
            });
        return Some((dest, task));
    }

    let name = lib.get("name").and_then(|v| v.as_str())?;
    let rel = maven_name_to_rel_path(name)?;
    let dest = join_slash_path(libs_root, &rel);

    let base_url = lib
        .get("url")
        .and_then(|u| u.as_str())
        .filter(|u| !u.is_empty())
        .unwrap_or("https://libraries.minecraft.net/");
    let full_url = format!("{}/{}", base_url.trim_end_matches('/'), rel);
    let mut urls = rewrite_urls(&full_url, mirror);
    // Also try BMCLAPI maven fallback for Fabric/Forge coordinates
    if !urls.iter().any(|u| u.contains("bmclapi2.bangbang93.com")) {
        let bmcl_maven = format!("https://bmclapi2.bangbang93.com/maven/{rel}");
        if mirror == MirrorMode::BmclApi {
            urls.insert(0, bmcl_maven);
        } else {
            urls.push(bmcl_maven);
        }
    }

    let task = DownloadTask {
        urls,
        dest: dest.clone(),
        sha1: lib.get("sha1").and_then(|s| s.as_str()).map(str::to_string),
        expected_size: lib.get("size").and_then(|n| n.as_u64()),
    };
    Some((dest, Some(task)))
}

fn resolve_native_jar_and_task(
    lib: &serde_json::Value,
    libs_root: &Path,
    mirror: MirrorMode,
) -> Option<(PathBuf, Option<DownloadTask>)> {
    let os_key = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    };
    let classifier_key = lib
        .pointer(&format!("/natives/{os_key}"))
        .and_then(|v| v.as_str())?
        .replace("${arch}", "64");
    let classifier = lib.pointer(&format!("/downloads/classifiers/{classifier_key}"))?;
    let rel = classifier.get("path").and_then(|v| v.as_str())?;
    let dest = join_slash_path(libs_root, rel);
    let task = classifier
        .get("url")
        .and_then(|u| u.as_str())
        .filter(|u| !u.is_empty())
        .map(|url| DownloadTask {
            urls: rewrite_urls(url, mirror),
            dest: dest.clone(),
            sha1: classifier.get("sha1").and_then(|s| s.as_str()).map(str::to_string),
            expected_size: classifier.get("size").and_then(|n| n.as_u64()),
        });
    Some((dest, task))
}

fn join_slash_path(root: &Path, rel: &str) -> PathBuf {
    let mut p = root.to_path_buf();
    for seg in rel.split('/') {
        if !seg.is_empty() {
            p.push(seg);
        }
    }
    p
}

/// Converts Maven coordinates `group:artifact:version[:classifier][@ext]` into a relative path.
pub fn maven_name_to_rel_path(coord: &str) -> Option<String> {
    let (main_part, ext) = match coord.split_once('@') {
        Some((m, e)) => (m, e),
        None => (coord, "jar"),
    };
    let parts: Vec<&str> = main_part.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let group_path = parts[0].replace('.', "/");
    let artifact = parts[1];
    let version = parts[2];
    let file_name = if parts.len() >= 4 && !parts[3].is_empty() {
        format!("{artifact}-{version}-{}.{ext}", parts[3])
    } else {
        format!("{artifact}-{version}.{ext}")
    };
    Some(format!("{group_path}/{artifact}/{version}/{file_name}"))
}

fn maven_dedup_key(coord: &str) -> String {
    let main_part = coord.split('@').next().unwrap_or(coord);
    let parts: Vec<&str> = main_part.split(':').collect();
    if parts.len() >= 4 {
        format!("{}:{}:{}", parts[0], parts[1], parts[3])
    } else if parts.len() >= 2 {
        format!("{}:{}", parts[0], parts[1])
    } else {
        coord.to_string()
    }
}

fn collect_argument_list(entries: &[serde_json::Value], out: &mut Vec<String>) {
    for entry in entries {
        if let Some(s) = entry.as_str() {
            out.push(s.to_string());
        } else if let Some(obj) = entry.as_object() {
            if !argument_rules_allow(obj) {
                continue;
            }
            if let Some(val) = obj.get("value") {
                if let Some(s) = val.as_str() {
                    out.push(s.to_string());
                } else if let Some(arr) = val.as_array() {
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            out.push(s.to_string());
                        }
                    }
                }
            }
        }
    }
}

fn argument_rules_allow(obj: &serde_json::Map<String, serde_json::Value>) -> bool {
    let Some(rules) = obj.get("rules").and_then(|v| v.as_array()) else {
        return true;
    };
    let os_name = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    };
    let mut allowed = false;
    for rule in rules {
        if rule.get("features").is_some() {
            continue;
        }
        let action = rule.get("action").and_then(|v| v.as_str()).unwrap_or("allow");
        let os_ok = match rule.pointer("/os/name").and_then(|v| v.as_str()) {
            Some(n) => n == os_name,
            None => true,
        };
        let arch_ok = match rule.pointer("/os/arch").and_then(|v| v.as_str()) {
            Some("x86") | Some("arm64") | Some("aarch64") => false,
            _ => true,
        };
        if os_ok && arch_ok {
            allowed = action == "allow";
        }
    }
    allowed
}

fn substitute_vars(template: &str, vars: &HashMap<&str, String>) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        let needle = format!("${{{k}}}");
        if out.contains(&needle) {
            out = out.replace(&needle, v);
        }
    }
    out
}

fn extract_natives(native_jars: &[PathBuf], natives_dir: &Path) -> Result<(), MinecraftError> {
    for jar_path in native_jars {
        let Ok(file) = File::open(jar_path) else {
            continue;
        };
        let Ok(mut archive) = zip::ZipArchive::new(file) else {
            continue;
        };
        for i in 0..archive.len() {
            let Ok(mut entry) = archive.by_index(i) else {
                continue;
            };
            let name = entry.name().to_string();
            if entry.is_dir()
                || name.starts_with("META-INF/")
                || name.ends_with(".git")
                || name.ends_with(".sha1")
            {
                continue;
            }
            let Some(file_name) = Path::new(&name).file_name() else {
                continue;
            };
            let dest = natives_dir.join(file_name);
            if dest.is_file()
                && fs::metadata(&dest).is_ok_and(|m| m.len() == entry.size())
            {
                continue;
            }
            if let Ok(mut out) = File::create(&dest) {
                let _ = std::io::copy(&mut entry, &mut out);
            }
        }
    }
    Ok(())
}

fn infer_java_major_from_version_name(ver: &str) -> u32 {
    if ver.starts_with("26.") {
        25
    } else if ver.contains("1.21") || ver.contains("1.20.5") || ver.contains("1.20.6") {
        21
    } else if ver.contains("1.20") || ver.contains("1.19") || ver.contains("1.18") {
        17
    } else if ver.contains("1.17") {
        16
    } else {
        8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_maven_coordinates_with_and_without_classifier() {
        assert_eq!(
            maven_name_to_rel_path("net.fabricmc:fabric-loader:0.17.2").as_deref(),
            Some("net/fabricmc/fabric-loader/0.17.2/fabric-loader-0.17.2.jar")
        );
        assert_eq!(
            maven_name_to_rel_path("org.lwjgl:lwjgl:3.3.3:natives-windows").as_deref(),
            Some("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar")
        );
    }
}
