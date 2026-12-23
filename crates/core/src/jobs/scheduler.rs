use super::*;
use std::fs::File;
use tokio::sync::Notify;

pub(super) static WAKE: Notify = Notify::const_new();

// Only queue admission and reservation share this lock. OS releases it on exit.
pub(crate) async fn queue_lock() -> Result<File> {
    file_lock(&data().join("queue.lock")).await
}

/// An exclusive lock between this process and the job workers, held while the returned file is open.
pub(crate) async fn file_lock(path: &std::path::Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
}

pub(super) fn waiting(job: &Value) -> bool {
    job["state"] == "queued" && job["scheduled"] == true && job["dispatchedAt"].is_null()
}

fn scope(job: &Value) -> &str {
    job["engineScopeId"]
        .as_str()
        .or(job["engineId"].as_str())
        .unwrap_or("local")
}

fn ids(job: &Value) -> impl Iterator<Item = &str> {
    job["containerIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn conflicts(a: &Value, b: &Value) -> bool {
    match (
        a["type"].as_str().unwrap_or_default(),
        b["type"].as_str().unwrap_or_default(),
    ) {
        ("containerAction", "containerAction") => {
            // Names may alias an ID. Only distinct non-overlapping ID prefixes are unambiguous.
            let is_id = |s: &str| {
                (12..=64).contains(&s.len())
                    && s.bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            };
            ids(a).next().is_none()
                || ids(b).next().is_none()
                || ids(a).any(|x| {
                    !is_id(x) || ids(b).any(|y| !is_id(y) || x.starts_with(y) || y.starts_with(x))
                })
        }
        ("containerAction", "pullImage" | "pruneImages" | "pruneVolumes" | "pruneNetworks")
        | ("pullImage" | "pruneImages" | "pruneVolumes" | "pruneNetworks", "containerAction") => {
            false
        }
        // Runtime, project and full prune operations can affect every container.
        _ => true,
    }
}

fn available(job: &Value, jobs: &[Value], limit: usize) -> usize {
    let mut free = limit;
    for other in jobs
        .iter()
        .filter(|j| j["id"] != job["id"] && scope(j) == scope(job))
    {
        if waiting(other) {
            if (other["order"].as_i64(), other["id"].as_str())
                > (job["order"].as_i64(), job["id"].as_str())
            {
                continue;
            }
        } else {
            free = free.saturating_sub(other["slots"].as_u64().unwrap_or(1) as usize);
        }
        if conflicts(job, other) {
            return 0;
        }
    }
    free.min(ids(job).count().max(1))
}

async fn dispatch() -> Result<bool> {
    let guard = queue_lock().await?;
    let mut jobs: Vec<_> = job_list().await?.into_iter().filter(active).collect();
    if !jobs.iter().any(waiting) {
        return Ok(false);
    }
    if data().join("runtime.lock").exists() {
        return Ok(true);
    }
    let limit = crate::state::settings().await?.max_parallel_jobs;
    jobs.sort_by_key(|j| j["order"].as_i64());
    let mut launch = Vec::new();
    let mut pending = false;
    for i in 0..jobs.len() {
        if !waiting(&jobs[i]) {
            continue;
        }
        let slots = available(&jobs[i], &jobs, limit);
        if slots == 0 {
            pending = true;
            continue;
        }
        let job = &mut jobs[i];
        let id = job["id"].as_str().unwrap().to_owned();
        job["slots"] = slots.into();
        job["dispatchedAt"] = now().into();
        let file = jobs_dir().join(format!("{id}.json"));
        atomic_json(&file, job).await?;
        launch.push((id, file, job.clone()));
    }
    drop(guard);
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    for (id, file, mut job) in launch {
        let exe = exe.clone();
        tokio::spawn(async move {
            if let Err(e) = launch_worker(&exe, &id).await {
                if let Err(error) = mark_launch_failure(&file, &mut job, e).await {
                    eprintln!("작업 시작 오류 기록 실패: {error}");
                }
            }
        });
    }
    Ok(pending)
}

async fn launch_worker(exe: &str, id: &str) -> Result<()> {
    // WMI does not inherit the development data directory or isolated test configuration.
    if std::env::var_os("NARU_DATA_DIR").is_some() {
        let mut cmd = tokio::process::Command::new(exe);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut worker = cmd.args(["--worker", id]).spawn()?;
        tokio::spawn(async move {
            let _ = worker.wait().await;
        });
    } else {
        detached(exe, &["--worker".into(), id.into()], None).await?;
    }
    Ok(())
}

async fn mark_launch_failure(
    file: &std::path::Path,
    job: &mut Value,
    error: anyhow::Error,
) -> Result<()> {
    let _guard = queue_lock().await?;
    let latest: Value = read_json(file, None).await?;
    if latest["state"] != "queued" {
        return Ok(());
    }
    job["state"] = "failed".into();
    job["error"] = error.to_string().into();
    job["finishedAt"] = now().into();
    atomic_json(file, job).await?;
    let _ = tokio::fs::remove_file(file.with_extension("input.json.private")).await;
    Ok(())
}

pub fn start_scheduler() {
    tokio::spawn(async {
        let mut recovery = tokio::time::interval(Duration::from_secs(5));
        recovery.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let delay = match dispatch().await {
                Ok(false) => {
                    WAKE.notified().await;
                    continue;
                }
                Ok(true) => 350,
                Err(e) => {
                    eprintln!("작업 대기열 오류: {e}");
                    2000
                }
            };
            tokio::select! {
                _ = WAKE.notified() => (),
                _ = tokio::time::sleep(Duration::from_millis(delay)) => (),
                _ = recovery.tick() => { let _ = reconcile_jobs().await; }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queued(n: u32, kind: &str, ids: &[&str]) -> Value {
        json!({"id": n.to_string(), "order": n, "type": kind, "state":"queued",
               "scheduled":true, "containerIds":ids, "engineScopeId":"local"})
    }

    #[test]
    fn conflicts_follow_target_and_queue_order() {
        let mut first = queued(1, "containerAction", &["aaaaaaaaaaaa"]);
        let same = queued(2, "containerAction", &["aaaaaaaaaaaa1234"]);
        let independent = queued(3, "containerAction", &["bbbbbbbbbbbb"]);
        assert_eq!(available(&first, std::slice::from_ref(&same), 4), 1);
        assert_eq!(available(&same, std::slice::from_ref(&first), 4), 0);
        first["dispatchedAt"] = now().into();
        assert_eq!(available(&independent, std::slice::from_ref(&first), 4), 1);
        assert_eq!(available(&independent, std::slice::from_ref(&first), 1), 0);
        first["state"] = "running".into();
        assert_eq!(available(&same, std::slice::from_ref(&first), 4), 0);
        first["engineScopeId"] = "remote".into();
        assert_eq!(available(&same, &[first], 1), 1);
    }

    #[test]
    fn maintenance_waits_and_cannot_be_starved() {
        let a = queued(1, "containerAction", &["aaaaaaaaaaaa"]);
        let b = queued(3, "containerAction", &["bbbbbbbbbbbb"]);
        for kind in [
            "pruneResources",
            "stopRuntime",
            "project",
            "updateContainer",
        ] {
            let barrier = queued(2, kind, &[]);
            assert_eq!(available(&barrier, std::slice::from_ref(&a), 4), 0);
            assert_eq!(available(&b, &[barrier], 4), 0);
        }
        assert_eq!(available(&b, &[queued(2, "pullImage", &[])], 4), 1);
    }

    #[test]
    fn batch_uses_remaining_capacity_and_reserves_every_target() {
        let mut batch = queued(
            1,
            "containerAction",
            &["aaaaaaaaaaaa", "bbbbbbbbbbbb", "cccccccccccc"],
        );
        let mut pull = queued(2, "pullImage", &[]);
        pull["state"] = "running".into();
        assert_eq!(available(&batch, &[pull], 3), 2);
        batch["slots"] = 2.into();
        batch["state"] = "running".into();
        assert_eq!(
            available(
                &queued(3, "containerAction", &["cccccccccccc"]),
                std::slice::from_ref(&batch),
                4
            ),
            0
        );
        assert_eq!(
            available(
                &queued(4, "containerAction", &["dddddddddddd"]),
                &[batch],
                2
            ),
            0
        );
    }
}
