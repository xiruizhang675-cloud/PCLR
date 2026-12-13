use futures_util::StreamExt;
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorMode {
    /// Domestic BMCLAPI first, automatic fallback to Mojang Official.
    BmclApi,
    /// Mojang Official first, automatic fallback to BMCLAPI.
    Official,
}

#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("网络请求失败: {0}")]
    Http(#[from] reqwest::Error),
    #[error("文件读写失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("所有镜像源均下载失败 ({dest}): {last_error}")]
    AllMirrorsFailed { dest: String, last_error: String },
    #[error("SHA1 校验不匹配: 期望 {expected}, 实际 {actual}")]
    ChecksumMismatch { expected: String, actual: String },
}

#[derive(Debug, Clone)]
pub struct DownloadTask {
    pub urls: Vec<String>,
    pub dest: PathBuf,
    pub sha1: Option<String>,
    pub expected_size: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct DownloadProgress {
    pub stage: String,
    pub completed_files: usize,
    pub total_files: usize,
    pub downloaded_bytes: u64,
    pub speed_bytes_per_sec: f64,
}

/// Rewrites Mojang/Minecraft official URLs into ordered mirror candidates.
pub fn rewrite_urls(official_url: &str, mode: MirrorMode) -> Vec<String> {
    let bmcl = to_bmclapi_url(official_url);
    match (mode, bmcl) {
        (MirrorMode::BmclApi, Some(mirror)) if mirror != official_url => {
            vec![mirror, official_url.to_string()]
        }
        (MirrorMode::Official, Some(mirror)) if mirror != official_url => {
            vec![official_url.to_string(), mirror]
        }
        _ => vec![official_url.to_string()],
    }
}

fn to_bmclapi_url(url: &str) -> Option<String> {
    const REPLACEMENTS: &[(&str, &str)] = &[
        ("https://piston-meta.mojang.com", "https://bmclapi2.bangbang93.com"),
        ("https://piston-data.mojang.com", "https://bmclapi2.bangbang93.com"),
        ("https://launchermeta.mojang.com", "https://bmclapi2.bangbang93.com"),
        ("https://launcher.mojang.com", "https://bmclapi2.bangbang93.com"),
        ("https://libraries.minecraft.net", "https://bmclapi2.bangbang93.com/maven"),
        ("https://maven.fabricmc.net", "https://bmclapi2.bangbang93.com/maven"),
        ("https://maven.minecraftforge.net", "https://bmclapi2.bangbang93.com/maven"),
        ("https://maven.neoforged.net/releases", "https://bmclapi2.bangbang93.com/maven"),
        ("https://meta.fabricmc.net", "https://bmclapi2.bangbang93.com/fabric-meta"),
        (
            "https://resources.download.minecraft.net",
            "https://bmclapi2.bangbang93.com/assets",
        ),
    ];

    for (from, to) in REPLACEMENTS {
        if let Some(rest) = url.strip_prefix(from) {
            return Some(format!("{to}{rest}"));
        }
    }
    None
}

#[derive(Clone)]
pub struct Downloader {
    client: reqwest::Client,
}

impl Downloader {
    pub fn new() -> Result<Self, DownloadError> {
        let client = reqwest::Client::builder()
            .user_agent("PCLR/0.1 (Plain Craft Launcher Rust)")
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(32)
            .build()?;
        Ok(Self { client })
    }

    pub async fn fetch_text(&self, urls: &[String]) -> Result<String, DownloadError> {
        let mut last_err = String::from("空 URL 列表");
        for url in urls {
            match self.client.get(url).send().await {
                Ok(resp) if resp.status().is_success() => match resp.text().await {
                    Ok(text) => return Ok(text),
                    Err(e) => last_err = e.to_string(),
                },
                Ok(resp) => last_err = format!("HTTP {} ({url})", resp.status()),
                Err(e) => last_err = format!("{e} ({url})"),
            }
        }
        Err(DownloadError::AllMirrorsFailed {
            dest: urls.first().cloned().unwrap_or_default(),
            last_error: last_err,
        })
    }

    /// Concurrently downloads a batch of files.
    /// All in-flight temporary `.part` files are strictly written inside `temp_dir`
    /// (`<PCLR_ROOT>\PCLR\cache\downloads`), never touching C:\Users\...\Temp.
    pub async fn download_batch<F>(
        &self,
        stage: impl Into<String>,
        tasks: Vec<DownloadTask>,
        temp_dir: &Path,
        concurrency: usize,
        on_progress: F,
    ) -> Result<(), DownloadError>
    where
        F: Fn(DownloadProgress) + Send + Sync + 'static,
    {
        fs::create_dir_all(temp_dir).await?;

        let total_files = tasks.len();
        let stage_name = Arc::new(stage.into());
        let completed = Arc::new(AtomicUsize::new(0));
        let downloaded_bytes = Arc::new(AtomicU64::new(0));
        let start_time = Instant::now();
        let on_progress = Arc::new(on_progress);
        let temp_dir = Arc::new(temp_dir.to_path_buf());
        let sem = Arc::new(Semaphore::new(concurrency.max(1)));
        let temp_seq = Arc::new(AtomicU64::new(1));

        on_progress(DownloadProgress {
            stage: (*stage_name).clone(),
            completed_files: 0,
            total_files,
            downloaded_bytes: 0,
            speed_bytes_per_sec: 0.0,
        });

        let mut handles = Vec::with_capacity(total_files);
        for task in tasks {
            let permit = sem.clone().acquire_owned().await.expect("semaphore open");
            let client = self.client.clone();
            let completed = completed.clone();
            let downloaded_bytes = downloaded_bytes.clone();
            let on_progress = on_progress.clone();
            let stage_name = stage_name.clone();
            let temp_dir = temp_dir.clone();
            let temp_seq = temp_seq.clone();

            handles.push(tokio::spawn(async move {
                let _permit = permit;
                let res = download_single_file(
                    &client,
                    &task,
                    &temp_dir,
                    temp_seq.fetch_add(1, Ordering::Relaxed),
                    &downloaded_bytes,
                )
                .await;

                if res.is_ok() {
                    let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                    let bytes = downloaded_bytes.load(Ordering::Relaxed);
                    let secs = start_time.elapsed().as_secs_f64().max(0.05);
                    if done == total_files || done % 4 == 0 || total_files <= 24 {
                        on_progress(DownloadProgress {
                            stage: (*stage_name).clone(),
                            completed_files: done,
                            total_files,
                            downloaded_bytes: bytes,
                            speed_bytes_per_sec: bytes as f64 / secs,
                        });
                    }
                }
                res
            }));
        }

        let mut first_error: Option<DownloadError> = None;
        for handle in handles {
            match handle.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) if first_error.is_none() => first_error = Some(e),
                Err(join_err) if first_error.is_none() => {
                    first_error = Some(DownloadError::AllMirrorsFailed {
                        dest: "worker".into(),
                        last_error: join_err.to_string(),
                    });
                }
                _ => {}
            }
        }

        if let Some(err) = first_error {
            return Err(err);
        }

        let bytes = downloaded_bytes.load(Ordering::Relaxed);
        let secs = start_time.elapsed().as_secs_f64().max(0.05);
        on_progress(DownloadProgress {
            stage: (*stage_name).clone(),
            completed_files: total_files,
            total_files,
            downloaded_bytes: bytes,
            speed_bytes_per_sec: bytes as f64 / secs,
        });

        Ok(())
    }
}

async fn download_single_file(
    client: &reqwest::Client,
    task: &DownloadTask,
    temp_dir: &Path,
    seq: u64,
    bytes_counter: &AtomicU64,
) -> Result<(), DownloadError> {
    // Skip if destination already exists and matches SHA1 (or size if no SHA1)
    if task.dest.is_file() {
        if let Some(expected_sha1) = &task.sha1 {
            if verify_file_sha1(&task.dest, expected_sha1).await.unwrap_or(false) {
                return Ok(());
            }
        } else if let Some(expected_size) = task.expected_size
            && let Ok(meta) = fs::metadata(&task.dest).await
            && meta.len() == expected_size
        {
            return Ok(());
        }
    }

    if let Some(parent) = task.dest.parent() {
        fs::create_dir_all(parent).await?;
    }

    let part_path = temp_dir.join(format!("pclr_dl_{}_{}.part", std::process::id(), seq));
    let mut last_error = String::from("未提供可用镜像链接");

    for url in &task.urls {
        for attempt in 0..2 {
            match stream_to_part(client, url, &part_path, task.sha1.as_deref(), bytes_counter).await
            {
                Ok(()) => {
                    // Atomically place verified file into `.minecraft/...`
                    if fs::rename(&part_path, &task.dest).await.is_err() {
                        fs::copy(&part_path, &task.dest).await?;
                        let _ = fs::remove_file(&part_path).await;
                    }
                    return Ok(());
                }
                Err(e) => {
                    let _ = fs::remove_file(&part_path).await;
                    last_error = format!("{e} (attempt {}, {url})", attempt + 1);
                }
            }
        }
    }

    Err(DownloadError::AllMirrorsFailed {
        dest: task.dest.display().to_string(),
        last_error,
    })
}

async fn stream_to_part(
    client: &reqwest::Client,
    url: &str,
    part_path: &Path,
    expected_sha1: Option<&str>,
    bytes_counter: &AtomicU64,
) -> Result<(), DownloadError> {
    let resp = client.get(url).send().await?.error_for_status()?;
    let mut stream = resp.bytes_stream();
    let mut file = fs::File::create(part_path).await?;
    let mut hasher = Sha1::new();

    while let Some(chunk) = stream.next().await {
        let data = chunk?;
        file.write_all(&data).await?;
        if expected_sha1.is_some() {
            hasher.update(&data);
        }
        bytes_counter.fetch_add(data.len() as u64, Ordering::Relaxed);
    }
    file.flush().await?;

    if let Some(expected) = expected_sha1 {
        let actual = hex::encode(hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(DownloadError::ChecksumMismatch {
                expected: expected.to_string(),
                actual,
            });
        }
    }
    Ok(())
}

pub async fn verify_file_sha1(path: &Path, expected: &str) -> std::io::Result<bool> {
    let mut file = fs::File::open(path).await?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    Ok(actual.eq_ignore_ascii_case(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_mojang_urls_to_bmclapi_with_fallback() {
        let manifest = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
        let urls = rewrite_urls(manifest, MirrorMode::BmclApi);
        assert_eq!(urls.len(), 2);
        assert_eq!(
            urls[0],
            "https://bmclapi2.bangbang93.com/mc/game/version_manifest_v2.json"
        );
        assert_eq!(urls[1], manifest);

        let lib = "https://libraries.minecraft.net/org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar";
        let lib_urls = rewrite_urls(lib, MirrorMode::BmclApi);
        assert_eq!(
            lib_urls[0],
            "https://bmclapi2.bangbang93.com/maven/org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar"
        );

        let asset = "https://resources.download.minecraft.net/ab/abcdef1234";
        let asset_urls = rewrite_urls(asset, MirrorMode::Official);
        assert_eq!(asset_urls[0], asset);
        assert_eq!(
            asset_urls[1],
            "https://bmclapi2.bangbang93.com/assets/ab/abcdef1234"
        );
    }
}
