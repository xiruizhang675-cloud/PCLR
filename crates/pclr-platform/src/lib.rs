use pclr_core::{JavaRuntime, MemoryMetrics, PclrPaths};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Resolves PCLR's strictly portable root directory.
/// Priority:
/// 1. `PCLR_HOME` environment variable (useful for development/custom deployment)
/// 2. The directory containing the running `pclr.exe` binary (default portable mode)
/// Never defaults to `%APPDATA%` or any C-drive user profile directory.
pub fn resolve_portable_paths() -> PclrPaths {
    if let Ok(custom) = std::env::var("PCLR_HOME")
        && !custom.trim().is_empty()
    {
        return PclrPaths::from_root(PathBuf::from(custom.trim()));
    }

    let root = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    PclrPaths::from_root(root)
}

/// Ensures PCLR's strict 3-item portable root structure exists (`.minecraft/` + `PCLR/` beside `PCLR.exe`)
/// without ever writing to C:\Users\...\AppData or %TEMP%.
pub fn ensure_portable_dirs(paths: &PclrPaths) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.versions_dir)?;
    std::fs::create_dir_all(&paths.data_dir)?;
    std::fs::create_dir_all(&paths.cache_dir)?;
    std::fs::create_dir_all(&paths.downloads_temp_dir)?;
    std::fs::create_dir_all(&paths.manifests_cache_dir)?;
    std::fs::create_dir_all(&paths.tmp_dir)?;
    std::fs::create_dir_all(&paths.logs_dir)?;
    std::fs::create_dir_all(&paths.runtime_dir)?;
    std::fs::create_dir_all(&paths.tools_dir)?;
    Ok(())
}

/// Returns current process memory usage (Working Set & Private Commit) in MiB.
pub fn current_process_memory() -> MemoryMetrics {
    #[cfg(windows)]
    {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        unsafe {
            let mut counters: PROCESS_MEMORY_COUNTERS_EX = zeroed();
            counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
            let ok = K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                counters.cb,
            );
            if ok != 0 {
                const MIB: f64 = 1024.0 * 1024.0;
                return MemoryMetrics {
                    working_set_mb: counters.WorkingSetSize as f64 / MIB,
                    private_bytes_mb: counters.PrivateUsage as f64 / MIB,
                };
            }
        }
        MemoryMetrics::default()
    }

    #[cfg(not(windows))]
    {
        MemoryMetrics::default()
    }
}

/// Fast non-blocking scan for installed Java runtimes without spawning JVM processes.
/// Checks PCLR's own portable `PCLR/runtime` directory first, then performs a read-only
/// lookup of existing system Java installations.
pub fn detect_java_runtimes(portable_runtime_dir: Option<&Path>) -> Vec<JavaRuntime> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();

    let mut push_if_valid = |exe: PathBuf| {
        if exe.is_file() {
            let raw_canonical = std::fs::canonicalize(&exe).unwrap_or(exe);
            let canonical = strip_windows_verbatim_prefix(raw_canonical);
            if seen.insert(canonical.clone()) {
                let home = canonical.parent().and_then(|bin| bin.parent());
                let label = home
                    .and_then(|h| h.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("Java")
                    .to_string();
                let major_version = home
                    .and_then(read_java_major_from_release)
                    .or_else(|| parse_major_from_name(&label))
                    .unwrap_or(0);
                found.push(JavaRuntime {
                    path: canonical,
                    label,
                    major_version,
                });
            }
        }
    };

    #[cfg(windows)]
    let java_bin = "javaw.exe";
    #[cfg(not(windows))]
    let java_bin = "java";

    if let Some(runtime_dir) = portable_runtime_dir
        && let Ok(entries) = std::fs::read_dir(runtime_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                push_if_valid(path.join("bin").join(java_bin));
            }
        }
    }

    if let Ok(java_home) = std::env::var("JAVA_HOME") {
        push_if_valid(PathBuf::from(java_home).join("bin").join(java_bin));
    }

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            push_if_valid(dir.join(java_bin));
        }
    }

    #[cfg(windows)]
    {
        let roots = [
            r"C:\Program Files\Java",
            r"C:\Program Files\Eclipse Adoptium",
            r"C:\Program Files\Microsoft",
            r"C:\Program Files\Zulu",
            r"C:\Program Files\BellSoft",
            r"C:\Program Files\Amazon Corretto",
            r"C:\Program Files\GraalVM",
            r"C:\Program Files (x86)\Java",
        ];
        for root in roots {
            if let Ok(entries) = std::fs::read_dir(root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        push_if_valid(path.join("bin").join(java_bin));
                    }
                }
            }
        }

        // Read-only scan of nested official Minecraft runtime trees (e.g. java-runtime-epsilon)
        let mut runtime_roots = vec![PathBuf::from(r"C:\Program Files (x86)\Minecraft Launcher\runtime")];
        if let Ok(appdata) = std::env::var("APPDATA") {
            runtime_roots.push(PathBuf::from(appdata).join(".minecraft").join("runtime"));
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            runtime_roots.push(
                PathBuf::from(local)
                    .join("Packages")
                    .join("Microsoft.4297127D64EC6_8wekyb3d8bbwe")
                    .join("LocalCache")
                    .join("Local")
                    .join("runtime"),
            );
        }
        for rt_root in runtime_roots {
            if let Ok(l1) = std::fs::read_dir(rt_root) {
                for e1 in l1.flatten() {
                    let p1 = e1.path();
                    if !p1.is_dir() {
                        continue;
                    }
                    push_if_valid(p1.join("bin").join(java_bin));
                    if let Ok(l2) = std::fs::read_dir(&p1) {
                        for e2 in l2.flatten() {
                            let p2 = e2.path();
                            if !p2.is_dir() {
                                continue;
                            }
                            push_if_valid(p2.join("bin").join(java_bin));
                            if let Ok(l3) = std::fs::read_dir(&p2) {
                                for e3 in l3.flatten() {
                                    let p3 = e3.path();
                                    if p3.is_dir() {
                                        push_if_valid(p3.join("bin").join(java_bin));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    found.sort_by(|a, b| b.major_version.cmp(&a.major_version));
    found
}

fn strip_windows_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

/// Reads `JAVA_VERSION="21.0.5"` from `<java_home>/release` in <0.1ms without spawning any JVM process.
fn read_java_major_from_release(java_home: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(java_home.join("release")).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("JAVA_VERSION=") {
            let clean = rest.trim().trim_matches('"');
            return parse_java_version_string(clean);
        }
    }
    None
}

fn parse_java_version_string(ver: &str) -> Option<u32> {
    let mut parts = ver.split(['.', '_', '-', '+']);
    let first: u32 = parts.next()?.parse().ok()?;
    if first == 1 {
        parts.next()?.parse().ok()
    } else {
        Some(first)
    }
}

fn parse_major_from_name(label: &str) -> Option<u32> {
    let lower = label.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_digit()) {
        if let Ok(n) = token.parse::<u32>()
            && (8..=30).contains(&n)
        {
            return Some(n);
        }
    }
    None
}

/// Picks the best matching Java runtime for a required Minecraft major Java version.
pub fn select_best_java<'a>(runtimes: &'a [JavaRuntime], required_major: u32) -> Option<&'a JavaRuntime> {
    if runtimes.is_empty() {
        return None;
    }
    // 1. Exact major match (critical for Java 8 / Java 17 / Java 21)
    if let Some(exact) = runtimes.iter().find(|j| j.major_version == required_major) {
        return Some(exact);
    }
    // 2. For Java 17+, pick the smallest runtime >= required_major
    if required_major >= 17 {
        if let Some(newer) = runtimes
            .iter()
            .filter(|j| j.major_version >= required_major)
            .min_by_key(|j| j.major_version)
        {
            return Some(newer);
        }
    }
    // 3. Fallback to highest detected runtime
    runtimes.first()
}

/// Protects sensitive bytes (e.g. Microsoft refresh tokens) using Windows DPAPI
/// so `PCLR\accounts.dat` stays strictly inside the portable folder while encrypted.
pub fn protect_local_bytes(plain: &[u8]) -> Vec<u8> {
    #[cfg(windows)]
    {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
        };
        use windows_sys::Win32::Foundation::LocalFree;

        unsafe {
            let in_blob = CRYPT_INTEGER_BLOB {
                cbData: plain.len() as u32,
                pbData: plain.as_ptr() as *mut u8,
            };
            let mut out_blob = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: null_mut(),
            };
            let ok = CryptProtectData(
                &in_blob,
                null(),
                null(),
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            );
            if ok != 0 && !out_blob.pbData.is_null() {
                let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
                let mut result = Vec::with_capacity(5 + slice.len());
                result.extend_from_slice(b"DPAPI");
                result.extend_from_slice(slice);
                LocalFree(out_blob.pbData.cast());
                return result;
            }
        }
    }
    plain.to_vec()
}

/// Decrypts bytes protected by `protect_local_bytes`.
pub fn unprotect_local_bytes(data: &[u8]) -> Option<Vec<u8>> {
    #[cfg(windows)]
    if let Some(cipher) = data.strip_prefix(b"DPAPI") {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::Security::Cryptography::{
            CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
        };
        use windows_sys::Win32::Foundation::LocalFree;

        unsafe {
            let in_blob = CRYPT_INTEGER_BLOB {
                cbData: cipher.len() as u32,
                pbData: cipher.as_ptr() as *mut u8,
            };
            let mut out_blob = CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: null_mut(),
            };
            let ok = CryptUnprotectData(
                &in_blob,
                null_mut(),
                null(),
                null_mut(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            );
            if ok != 0 && !out_blob.pbData.is_null() {
                let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
                let result = slice.to_vec();
                LocalFree(out_blob.pbData.cast());
                return Some(result);
            }
        }
        return None;
    }
    Some(data.to_vec())
}

/// Opens a URL in the default browser (used for Microsoft OAuth).
pub fn open_url(url: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        Command::new("cmd").args(["/C", "start", "", url]).spawn()?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(url).spawn()?;
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(url).spawn()?;
        Ok(())
    }
}

/// Copies a short string (such as a Microsoft one-time login code) to the OS clipboard.
pub fn copy_to_clipboard(text: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::io::Write;
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut child = Command::new("clip.exe")
            .stdin(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        let _ = child.wait();
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        Ok(())
    }
}

/// Decodes raw process stdout/stderr bytes: tries UTF-8 first, then falls back to
/// the Windows active codepage (e.g. GBK/CP936 on Chinese Windows) so JVM errors
/// are never dropped or garbled.
pub fn decode_console_bytes(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
        if !bytes.is_empty() && bytes.len() <= i32::MAX as usize {
            unsafe {
                let len = MultiByteToWideChar(
                    CP_ACP,
                    0,
                    bytes.as_ptr(),
                    bytes.len() as i32,
                    std::ptr::null_mut(),
                    0,
                );
                if len > 0 {
                    let mut wide = vec![0u16; len as usize];
                    let written = MultiByteToWideChar(
                        CP_ACP,
                        0,
                        bytes.as_ptr(),
                        bytes.len() as i32,
                        wide.as_mut_ptr(),
                        len,
                    );
                    if written > 0 {
                        return String::from_utf16_lossy(&wide[..written as usize]);
                    }
                }
            }
        }
    }

    String::from_utf8_lossy(bytes).into_owned()
}

/// Opens a directory in the OS native file manager.
pub fn open_in_file_manager(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        Command::new("explorer.exe").arg(path).spawn()?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(path).spawn()?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(path).spawn()?;
        Ok(())
    }
}

/// Human-readable active Slint backend label (respects `SLINT_BACKEND`).
pub fn active_renderer_label() -> String {
    match std::env::var("SLINT_BACKEND") {
        Ok(val) if !val.trim().is_empty() => val,
        _ => "winit-femtovg (默认 GPU)".to_string(),
    }
}
