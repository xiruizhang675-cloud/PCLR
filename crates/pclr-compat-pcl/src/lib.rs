use pclr_core::{LoaderKind, ScanReport, VersionInfo};
use std::fs;
use std::path::Path;
use std::time::Instant;

/// Lossless reader/writer for PCL2's `PCL/Setup.ini` (`Key:Value` format).
/// Preserves unknown keys, comments, and original line ordering so PCLR can
/// coexist cleanly alongside original PCL2.
#[derive(Debug, Clone, Default)]
pub struct PclIni {
    lines: Vec<IniLine>,
}

#[derive(Debug, Clone)]
enum IniLine {
    Entry {
        key: String,
        sep: char,
        value: String,
    },
    Raw(String),
}

impl PclIni {
    pub fn parse(content: &str) -> Self {
        let mut lines = Vec::new();
        for raw in content.lines() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                lines.push(IniLine::Raw(raw.to_string()));
                continue;
            }
            // PCL2 native Setup.ini uses `Key:Value`; also tolerate `Key=Value`.
            if let Some((k, v)) = raw.split_once(':') {
                let key = k.trim();
                if !key.is_empty() && !key.contains('=') {
                    lines.push(IniLine::Entry {
                        key: key.to_string(),
                        sep: ':',
                        value: v.to_string(),
                    });
                    continue;
                }
            }
            if let Some((k, v)) = raw.split_once('=') {
                let key = k.trim();
                if !key.is_empty() {
                    lines.push(IniLine::Entry {
                        key: key.to_string(),
                        sep: '=',
                        value: v.to_string(),
                    });
                    continue;
                }
            }
            lines.push(IniLine::Raw(raw.to_string()));
        }
        Self { lines }
    }

    pub fn load(path: &Path) -> std::io::Result<Self> {
        let text = fs::read_to_string(path)?;
        Ok(Self::parse(&text))
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.lines.iter().find_map(|line| match line {
            IniLine::Entry {
                key: k,
                value,
                ..
            } if k.eq_ignore_ascii_case(key) => Some(value.as_str()),
            _ => None,
        })
    }

    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(|v| match v.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        })
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        for line in &mut self.lines {
            if let IniLine::Entry {
                key: k,
                value: existing,
                ..
            } = line
                && k.eq_ignore_ascii_case(&key)
            {
                *existing = value;
                return;
            }
        }
        self.lines.push(IniLine::Entry {
            key,
            sep: ':',
            value,
        });
    }

    pub fn serialize(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            match line {
                IniLine::Entry { key, sep, value } => {
                    out.push_str(key);
                    out.push(*sep);
                    out.push_str(value);
                }
                IniLine::Raw(raw) => out.push_str(raw),
            }
            out.push_str("\r\n");
        }
        out
    }
}

/// Scans a `.minecraft` directory following PCL2's version isolation and `PCL/Setup.ini` conventions.
pub fn scan_minecraft_dir(game_dir: &Path) -> ScanReport {
    let start = Instant::now();
    let versions_dir = game_dir.join("versions");

    if !versions_dir.is_dir() {
        return ScanReport {
            game_dir: game_dir.to_path_buf(),
            exists: game_dir.is_dir(),
            versions: Vec::new(),
            scan_elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        };
    }

    let mut versions = Vec::new();
    if let Ok(entries) = fs::read_dir(&versions_dir) {
        for entry in entries.flatten() {
            let ver_dir = entry.path();
            if !ver_dir.is_dir() {
                continue;
            }
            let Some(name) = ver_dir.file_name().and_then(|n| n.to_str()).map(str::to_string)
            else {
                continue;
            };

            let json_path = ver_dir.join(format!("{name}.json"));
            if !json_path.is_file() {
                continue;
            }

            let (mc_version, loader) = inspect_version_json(&json_path, &name);

            let pcl_ini_path = ver_dir.join("PCL").join("Setup.ini");
            let (has_pcl_ini, starred, custom_info, ini_isolation) =
                if let Ok(ini) = PclIni::load(&pcl_ini_path) {
                    let starred = ini.get_bool("VersionStar").unwrap_or(false);
                    let custom_info = ini
                        .get("VersionCustomInfo")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    // PCL2 VersionArgumentIndie: 1 = enabled, 2 = disabled, 0/absent = inherit
                    let ini_iso = match ini.get("VersionArgumentIndie").map(str::trim) {
                        Some("1") => Some(true),
                        Some("2") => Some(false),
                        _ => None,
                    };
                    (true, starred, custom_info, ini_iso)
                } else {
                    (false, false, None, None)
                };

            let has_local_data = ver_dir.join("mods").is_dir()
                || ver_dir.join("saves").is_dir()
                || ver_dir.join("config").is_dir();
            let isolated = ini_isolation.unwrap_or(has_local_data);

            let mods_dir = if isolated {
                ver_dir.join("mods")
            } else {
                game_dir.join("mods")
            };
            let (enabled_mods, disabled_mods) = count_mods(&mods_dir);

            versions.push(VersionInfo {
                name,
                dir: ver_dir,
                mc_version,
                loader,
                isolated,
                starred,
                custom_info,
                enabled_mods,
                disabled_mods,
                has_pcl_ini,
            });
        }
    }

    versions.sort_by(|a, b| {
        b.starred
            .cmp(&a.starred)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    ScanReport {
        game_dir: game_dir.to_path_buf(),
        exists: true,
        versions,
        scan_elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
    }
}

/// Toggles `VersionStar` inside `<version_dir>/PCL/Setup.ini` losslessly.
pub fn set_version_star(version_dir: &Path, starred: bool) -> std::io::Result<()> {
    let pcl_dir = version_dir.join("PCL");
    fs::create_dir_all(&pcl_dir)?;
    let ini_path = pcl_dir.join("Setup.ini");
    let mut ini = PclIni::load(&ini_path).unwrap_or_default();
    ini.set("VersionStar", if starred { "True" } else { "False" });
    fs::write(&ini_path, ini.serialize())
}

fn inspect_version_json(path: &Path, fallback_name: &str) -> (String, LoaderKind) {
    let Ok(raw) = fs::read_to_string(path) else {
        return (fallback_name.to_string(), LoaderKind::Unknown);
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return (fallback_name.to_string(), LoaderKind::Unknown);
    };

    let mc_version = val
        .get("inheritsFrom")
        .and_then(|v| v.as_str())
        .or_else(|| val.get("id").and_then(|v| v.as_str()))
        .unwrap_or(fallback_name)
        .to_string();

    let mut loader = LoaderKind::Vanilla;
    if let Some(libs) = val.get("libraries").and_then(|v| v.as_array()) {
        for lib in libs {
            if let Some(name) = lib.get("name").and_then(|n| n.as_str()) {
                let lower = name.to_ascii_lowercase();
                if lower.contains("neoforged") || lower.contains("neoforge") {
                    loader = LoaderKind::NeoForge;
                    break;
                }
                if lower.contains("quiltmc") {
                    loader = LoaderKind::Quilt;
                    break;
                }
                if lower.contains("fabricmc:fabric-loader") {
                    loader = LoaderKind::Fabric;
                    break;
                }
                if lower.contains("minecraftforge") {
                    loader = LoaderKind::Forge;
                    break;
                }
                if lower.contains("optifine") {
                    loader = LoaderKind::OptiFine;
                }
            }
        }
    }

    (mc_version, loader)
}

fn count_mods(mods_dir: &Path) -> (usize, usize) {
    let Ok(entries) = fs::read_dir(mods_dir) else {
        return (0, 0);
    };
    let mut enabled = 0;
    let mut disabled = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".jar") {
            enabled += 1;
        } else if lower.ends_with(".jar.disabled") || lower.ends_with(".jar.old") {
            disabled += 1;
        }
    }
    (enabled, disabled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcl_ini_roundtrip_preserves_unknown_keys() {
        let sample = "VersionStar:True\r\nVersionCustomInfo:我的生电服\r\nUnknownFutureKey:abc:123\r\n";
        let mut ini = PclIni::parse(sample);
        assert_eq!(ini.get_bool("VersionStar"), Some(true));
        assert_eq!(ini.get("VersionCustomInfo"), Some("我的生电服"));
        assert_eq!(ini.get("UnknownFutureKey"), Some("abc:123"));

        ini.set("VersionStar", "False");
        let serialized = ini.serialize();
        assert!(serialized.contains("VersionStar:False"));
        assert!(serialized.contains("UnknownFutureKey:abc:123"));
    }
}
