//! Keeps why the engine's state could not be read. The desktop app has no console, so without this file a
//! failed check leaves no trace. Only changes are written, not every poll.
use crate::state::data;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const LIMIT: u64 = 256 * 1024;

pub fn file() -> PathBuf {
    data().join("engine-status.log")
}

/// The line to write when a check starts failing or stops failing, if it did.
fn change(was_failing: bool, error: Option<&str>, running: bool, took: Duration) -> Option<String> {
    match (was_failing, error) {
        (false, Some(e)) => Some(format!("엔진 상태 확인 실패({:.1}초): {}", took.as_secs_f64(), e.trim())),
        (true, None) if running => Some("엔진 응답 확인".into()),
        (true, None) => Some("엔진 종료 확인".into()),
        _ => None,
    }
}

/// Notes the result of one state check. `running` tells an answering engine from one that was stopped.
pub async fn record(error: Option<&str>, running: bool, took: Duration) {
    static FAILING: AtomicBool = AtomicBool::new(false);
    let was_failing = FAILING.swap(error.is_some(), Ordering::SeqCst);
    let Some(line) = change(was_failing, error, running, took) else { return };
    if let Err(e) = append(&file(), &format!("{} {line}\n", crate::jobs::now()), LIMIT).await {
        eprintln!("엔진 상태 기록 실패: {e}");
    }
}

/// A file past `limit` is kept once as `.old`, so the log never grows without end.
async fn append(file: &Path, line: &str, limit: u64) -> Result<()> {
    if tokio::fs::metadata(file).await.is_ok_and(|m| m.len() > limit) {
        tokio::fs::rename(file, file.with_extension("log.old")).await?;
    }
    let mut log = tokio::fs::OpenOptions::new().create(true).append(true).open(file).await?;
    log.write_all(line.as_bytes()).await?;
    log.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changes_of_the_engine_check_are_written() {
        let took = Duration::from_millis(5100);
        let failed = change(false, Some("시간 초과\n"), true, took);
        assert_eq!(failed.as_deref(), Some("엔진 상태 확인 실패(5.1초): 시간 초과"));
        assert_eq!(change(true, Some("시간 초과"), true, took), None);
        assert_eq!(change(true, None, true, took).as_deref(), Some("엔진 응답 확인"));
        assert_eq!(change(true, None, false, took).as_deref(), Some("엔진 종료 확인"));
        assert_eq!(change(false, None, true, took), None);
    }

    #[tokio::test]
    async fn the_status_log_starts_over_past_its_limit() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("naru-status-log-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await?;
        let file = dir.join("engine-status.log");
        append(&file, "first\n", 8).await?;
        append(&file, "second\n", 8).await?;
        append(&file, "third\n", 8).await?;
        assert_eq!(tokio::fs::read_to_string(&file).await?, "third\n");
        assert_eq!(tokio::fs::read_to_string(dir.join("engine-status.log.old")).await?, "first\nsecond\n");
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }
}
