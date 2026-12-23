//! Reads and updates `%USERPROFILE%\.wslconfig` (`[wsl2]` processors and memory,
//! `[experimental]` autoMemoryReclaim) while preserving every other section, key and comment.
use crate::runner::{args, command, Opts};
use crate::web::invalid;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WslConfig {
    pub processors: Option<u32>,
    pub memory_gb: Option<u32>,
    pub auto_memory_reclaim: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WslConfigView {
    pub path: String,
    pub host_cpus: usize,
    #[serde(flatten)]
    pub config: WslConfig,
}

pub fn config_path() -> PathBuf {
    PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join(".wslconfig")
}

fn parse_memory_gb(raw: &str) -> Option<u32> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(num) = s.strip_suffix("gb").or_else(|| s.strip_suffix('g')) {
        num.trim().parse::<u32>().ok().filter(|v| *v > 0)
    } else if let Some(num) = s.strip_suffix("mb").or_else(|| s.strip_suffix('m')) {
        num.trim().parse::<u32>().ok().map(|mb| (mb / 1024).max(1))
    } else {
        None
    }
}

/// Section and key of each managed setting, as WSL reads them. WSL 2 only honours
/// `autoMemoryReclaim` under `[experimental]`; it ignores the key under `[wsl2]`.
const PROCESSORS: (&str, &str) = ("wsl2", "processors");
const MEMORY: (&str, &str) = ("wsl2", "memory");
const RECLAIM: (&str, &str) = ("experimental", "autoMemoryReclaim");

/// Older Naru releases wrote `autoMemoryReclaim` under `[wsl2]`, where WSL ignores it.
/// Saving removes that stray line so the file holds only the value WSL applies.
fn is_stale(section: &str, key: &str) -> bool {
    section.eq_ignore_ascii_case("wsl2") && key.eq_ignore_ascii_case(RECLAIM.1)
}

fn section_name(line: &str) -> Option<&str> {
    (line.starts_with('[') && line.ends_with(']')).then(|| line[1..line.len() - 1].trim())
}

fn is_comment(line: &str) -> bool {
    line.starts_with('#') || line.starts_with(';')
}

pub fn parse(text: &str) -> WslConfig {
    let mut cfg = WslConfig::default();
    let mut section = String::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || is_comment(line) {
            continue;
        }
        if let Some(name) = section_name(line) {
            section = name.to_ascii_lowercase();
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim();
        let val = v.trim();
        let is = |(sec, name): (&str, &str)| section == sec && key.eq_ignore_ascii_case(name);
        if is(PROCESSORS) {
            cfg.processors = val.parse::<u32>().ok().filter(|n| *n > 0);
        } else if is(MEMORY) {
            cfg.memory_gb = parse_memory_gb(val);
        } else if is(RECLAIM) {
            let lower = val.to_ascii_lowercase();
            if matches!(lower.as_str(), "gradual" | "dropcache" | "disabled") {
                cfg.auto_memory_reclaim = Some(lower);
            }
        }
    }
    cfg
}

pub fn validate(cfg: &WslConfig) -> Result<()> {
    let max_cpus = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(64).max(64);
    if let Some(p) = cfg.processors {
        if p == 0 || p > max_cpus {
            return Err(invalid(format!("CPU 코어 수는 1~{max_cpus} 사이로 입력해 주세요.")));
        }
    }
    if let Some(m) = cfg.memory_gb {
        if m == 0 || m > 512 {
            return Err(invalid("메모리 크기는 1~512 GB 사이로 입력해 주세요."));
        }
    }
    if let Some(reclaim) = cfg.auto_memory_reclaim.as_deref().filter(|s| !s.is_empty()) {
        if !matches!(reclaim, "gradual" | "dropcache" | "disabled") {
            return Err(invalid("메모리 회수 방식은 gradual, dropcache, disabled 중 하나여야 합니다."));
        }
    }
    Ok(())
}

/// Updates only `processors` and `memory` under `[wsl2]` and `autoMemoryReclaim` under
/// `[experimental]`, creating either section when needed. All other sections, keys, and
/// comments are preserved verbatim.
pub fn update_text(existing: &str, cfg: &WslConfig) -> String {
    let wanted: [((&str, &str), Option<String>); 3] = [
        (PROCESSORS, cfg.processors.map(|n| n.to_string())),
        (MEMORY, cfg.memory_gb.map(|n| format!("{n}GB"))),
        (RECLAIM, cfg.auto_memory_reclaim.as_deref().filter(|s| !s.is_empty()).map(str::to_string)),
    ];

    let mut out: Vec<String> = Vec::new();
    let mut section = String::new();
    let mut written = [false; 3];

    // Adds the settings of `section` that were not in the file, after the section's last
    // non-blank line so the blank line before the next header stays where it was.
    let flush = |out: &mut Vec<String>, written: &mut [bool; 3], section: &str| {
        let mut at = out.len();
        while at > 0 && out[at - 1].trim().is_empty() {
            at -= 1;
        }
        for (i, ((sec, key), val)) in wanted.iter().enumerate() {
            if *sec == section && !written[i] {
                if let Some(v) = val {
                    out.insert(at, format!("{key}={v}"));
                    at += 1;
                }
                written[i] = true;
            }
        }
    };

    for raw_line in existing.lines() {
        let trimmed = raw_line.trim();
        if let Some(name) = section_name(trimmed) {
            flush(&mut out, &mut written, &section);
            section = name.to_ascii_lowercase();
            out.push(raw_line.to_string());
            continue;
        }
        if !is_comment(trimmed) {
            if let Some((k, _)) = trimmed.split_once('=') {
                let key = k.trim();
                if is_stale(&section, key) {
                    continue;
                }
                let found = wanted
                    .iter()
                    .position(|((sec, name), _)| *sec == section && name.eq_ignore_ascii_case(key));
                if let Some(idx) = found {
                    if !written[idx] {
                        if let Some(v) = &wanted[idx].1 {
                            out.push(format!("{}={v}", wanted[idx].0 .1));
                        }
                        written[idx] = true;
                    }
                    continue;
                }
            }
        }
        out.push(raw_line.to_string());
    }
    flush(&mut out, &mut written, &section);

    // Sections the file did not have yet, in the order WSL documents them.
    for sec in ["wsl2", "experimental"] {
        let missing = wanted.iter().enumerate().any(|(i, ((s, _), v))| *s == sec && !written[i] && v.is_some());
        if missing {
            if out.last().is_some_and(|l| !l.trim().is_empty()) {
                out.push(String::new());
            }
            out.push(format!("[{sec}]"));
            flush(&mut out, &mut written, sec);
        }
    }

    if out.is_empty() {
        String::new()
    } else {
        format!("{}\r\n", out.join("\r\n"))
    }
}

/// Only a missing file counts as empty. Any other failure (locked, UTF-16) must stop a save, which would
/// otherwise replace the user's settings with Naru's alone.
async fn read_text(path: &Path) -> Result<String> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(text.trim_start_matches('\u{feff}').to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e).with_context(|| format!("{} 파일을 읽을 수 없습니다. UTF-8 형식인지, 다른 프로그램이 열고 있는지 확인해 주세요.", path.display())),
    }
}

pub async fn load() -> Result<WslConfigView> {
    let path = config_path();
    let text = read_text(&path).await?;
    let host_cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    Ok(WslConfigView { path: path.to_string_lossy().into_owned(), host_cpus, config: parse(&text) })
}

pub async fn save(cfg: WslConfig) -> Result<WslConfigView> {
    validate(&cfg)?;
    let path = config_path();
    save_to(&path, &cfg).await?;
    load().await
}

async fn save_to(path: &Path, cfg: &WslConfig) -> Result<()> {
    let existing = read_text(path).await?;
    let updated = update_text(&existing, cfg);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = path.with_extension(format!("wslconfig.{}.tmp", std::process::id()));
    tokio::fs::write(&tmp, updated).await?;
    tokio::fs::rename(&tmp, path).await?;
    Ok(())
}

/// Shuts down the WSL 2 VM so new `.wslconfig` settings take effect on next start.
pub async fn shutdown_wsl() -> Result<()> {
    command("wsl.exe", &args(["--shutdown"]), Opts::timeout(30)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_update_preserves_other_sections_and_comments() {
        let initial = "# user comment\n[wsl2]\nnetworkingMode=nat\nmemory=8192MB\nprocessors=4\n\n[experimental]\nsparseVhd=true\n";
        let parsed = parse(initial);
        assert_eq!(parsed, WslConfig { processors: Some(4), memory_gb: Some(8), auto_memory_reclaim: None });

        let next = WslConfig { processors: Some(6), memory_gb: None, auto_memory_reclaim: Some("gradual".into()) };
        let updated = update_text(initial, &next);
        assert!(updated.contains("# user comment"));
        assert!(updated.contains("networkingMode=nat"));
        assert!(updated.contains("processors=6"));
        assert!(!updated.contains("memory="));
        assert!(updated.contains("autoMemoryReclaim=gradual"));
        assert!(updated.contains("[experimental]"));
        assert!(updated.contains("sparseVhd=true"));
        assert_eq!(parse(&updated), next);
    }

    #[test]
    fn creates_wsl2_section_when_missing() {
        let cfg = WslConfig { processors: Some(4), memory_gb: Some(12), auto_memory_reclaim: Some("dropcache".into()) };
        let updated = update_text("", &cfg);
        assert_eq!(updated, "[wsl2]\r\nprocessors=4\r\nmemory=12GB\r\n\r\n[experimental]\r\nautoMemoryReclaim=dropcache\r\n");
        assert_eq!(parse(&updated), cfg);
    }

    #[test]
    fn reads_reclaim_only_from_experimental_section() {
        let text = "[wsl2]\nmemory=48GB\n\n[experimental]\nautoMemoryReclaim=gradual\n";
        assert_eq!(
            parse(text),
            WslConfig { processors: None, memory_gb: Some(48), auto_memory_reclaim: Some("gradual".into()) }
        );
        // WSL ignores the key under [wsl2], so Naru must not report it as applied.
        assert_eq!(parse("[wsl2]\nautoMemoryReclaim=gradual\n").auto_memory_reclaim, None);
    }

    #[test]
    fn writes_reclaim_into_existing_experimental_section_and_drops_stale_wsl2_key() {
        let initial = "[wsl2]\nmemory=48GB\nautoMemoryReclaim=gradual\n\n[experimental]\nsparseVhd=true\n";
        let cfg = WslConfig { processors: None, memory_gb: Some(32), auto_memory_reclaim: Some("dropcache".into()) };
        let updated = update_text(initial, &cfg);
        assert_eq!(
            updated,
            "[wsl2]\r\nmemory=32GB\r\n\r\n[experimental]\r\nsparseVhd=true\r\nautoMemoryReclaim=dropcache\r\n"
        );
        assert_eq!(parse(&updated), cfg);
    }

    #[test]
    fn clearing_reclaim_removes_it_and_keeps_other_experimental_keys() {
        let initial = "[wsl2]\nmemory=48GB\n\n[experimental]\nautoMemoryReclaim=gradual\nsparseVhd=true\n";
        let cfg = WslConfig { processors: None, memory_gb: Some(48), auto_memory_reclaim: None };
        assert_eq!(update_text(initial, &cfg), "[wsl2]\r\nmemory=48GB\r\n\r\n[experimental]\r\nsparseVhd=true\r\n");
    }

    /// Saving rewrites .wslconfig, so a file in another encoding must not be taken for an empty one.
    #[tokio::test]
    async fn an_unreadable_wslconfig_is_not_overwritten() {
        let file = std::env::temp_dir().join(format!("naru-wslconfig-{}", uuid::Uuid::new_v4()));
        assert_eq!(read_text(&file).await.unwrap(), "");
        std::fs::write(&file, "\u{feff}[wsl2]\nmemory=8GB\n").unwrap();
        assert_eq!(parse(&read_text(&file).await.unwrap()).memory_gb, Some(8));
        let utf16 = [0xff, 0xfe, b'[', 0, b'w', 0];
        std::fs::write(&file, utf16).unwrap();
        let cfg = WslConfig { processors: Some(2), memory_gb: None, auto_memory_reclaim: None };
        assert!(save_to(&file, &cfg).await.is_err());
        assert_eq!(std::fs::read(&file).unwrap(), utf16);
        std::fs::remove_file(&file).unwrap();
    }
}
