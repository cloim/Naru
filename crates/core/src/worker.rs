//! A job worker process: `naru --worker <id>` runs one persisted job and records how it ended.
use crate::containers::{batch_set_container_locks, is_container_locked, load_container_locks};
use crate::context::{remote_target, with_target, Target};
use crate::engine::{self, cli, close_remote_connections};
use crate::extensions::{install_extension, uninstall_extension};
use crate::forwarding::{create_forward, remove_forward, stop_forward};
use crate::jobs::{assert_job_target, jobs_dir, now, validate_job};
use crate::projects::{self, find_project, save_managed_project, LABEL_PROJECT, LABEL_SERVICE};
use crate::registry::ensure_credential_helper;
use crate::runner::{args, command, distributions, wsl, Log, Opts};
use crate::runtime::{self, download_verified, kubectl, require_ready, sha256};
use crate::state::{atomic_json, data, read_json, save_settings, Settings, DISTRO};
use crate::tools::{ensure_windows_tool, sync_cli_proxies, user_docker_config};
use anyhow::{bail, Result};
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Write;
use std::sync::{Arc, Mutex};

const TRIVY_URL: &str = "https://github.com/aquasecurity/trivy/releases/download/v0.72.0/trivy_0.72.0_Linux-64bit.tar.gz";
const TRIVY_SHA256: &str = "bbb64b9695866ce4a7a8f5c9592002c5961cab378577fa3f8a040df362b9b2ea";

/// Runs the job and returns the process exit code.
pub async fn run_worker(id: &str) -> i32 {
    if !Regex::new(r"^[a-f0-9-]{36}$").unwrap().is_match(id) {
        eprintln!("Invalid job id");
        return 2;
    }
    let dir = jobs_dir();
    let file = dir.join(format!("{id}.json"));
    let input_file = dir.join(format!("{id}.input.json.private"));
    let log_file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{id}.log")))
    {
        Ok(f) => Arc::new(Mutex::new(f)),
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let log: Log = {
        let log_file = log_file.clone();
        Arc::new(move |text: &str| {
            let _ = log_file.lock().unwrap().write_all(text.as_bytes());
        })
    };
    // Claim the reservation once, including when a delayed launch races recovery.
    let guard = match crate::jobs::scheduler::queue_lock().await {
        Ok(guard) => guard,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let mut job: Value = match read_json(&file, None).await {
        Ok(j) => j,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let target: Target = match serde_json::from_value(job["target"].clone()) {
        Ok(t) => t,
        Err(_) => Target::local(),
    };
    if job["engineId"].is_string() && job["engineId"].as_str() != Some(target.id.as_str()) {
        eprintln!("작업의 엔진 정보가 잘못되었습니다.");
        return 1;
    }
    if job["state"] != "queued" || !job["dispatchedAt"].is_string() {
        eprintln!("작업 실행 예약이 없습니다.");
        return 1;
    }
    let result: Result<Option<&str>> = with_target(target, async {
        let kind = job["type"].as_str().unwrap_or_default().to_string();
        assert_job_target(&kind)?;
        let p = validate_job(&kind, &read_json(&input_file, None).await?)?;
        job["state"] = "running".into();
        job["pid"] = std::process::id().into();
        job["startedAt"] = now().into();
        atomic_json(&file, &job).await?;
        drop(guard);
        let slots = job["slots"].as_u64().unwrap_or(1).clamp(1, 16) as usize;
        execute(id, &kind, &p, &log, slots).await
    })
    .await;
    let code = match result {
        Ok(notice) => {
            job["state"] = "succeeded".into();
            if let Some(notice) = notice {
                job["notice"] = notice.into();
            }
            0
        }
        Err(e) => {
            log(&format!("\n오류: {e:#}\n"));
            job["state"] = "failed".into();
            job["error"] = format!("{e:#}").into();
            1
        }
    };
    job["finishedAt"] = now().into();
    close_remote_connections();
    let _ = atomic_json(&file, &job).await;
    let _ = tokio::fs::remove_file(&input_file).await;
    code
}

fn s<'a>(p: &'a Value, key: &str) -> &'a str {
    p[key].as_str().unwrap_or_default()
}

async fn wslpath(path: &str) -> Result<String> {
    wsl(&args(["wslpath", "-a", path]), Opts::default()).await
}

fn windows_path(value: &str) -> bool {
    matches!(value.as_bytes(), [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
}

/// The screen creates containers with `--mount`, which needs an existing source, so a missing folder is
/// refused here in plain words, and a missing drive before WSL can make anything of it.
fn check_mount_source(source: &str) -> Result<()> {
    if !windows_path(source) {
        return Ok(());
    }
    match crate::paths::check_host_source(source, std::path::Path::exists) {
        Err(message) => bail!(message),
        Ok(crate::paths::HostSource::FolderMissing) => bail!("{source} 폴더가 없습니다. 경로를 확인하거나 폴더를 먼저 만들어 주세요."),
        Ok(crate::paths::HostSource::Present) => Ok(()),
    }
}

/// Shown when a stop or removal found nothing left to do; the screens have a translation for it.
const ALREADY_GONE: &str = "이미 삭제된 컨테이너입니다. 목록을 갱신했습니다.";

/// A list can be older than the engine, for one when a `--rm` container ended meanwhile. Stopping or removing
/// a container that is gone has the asked result, so it is Ok(true); any other action needs the container.
fn settle_missing(action: &str, error: anyhow::Error) -> Result<bool> {
    if !format!("{error:#}").to_ascii_lowercase().contains("no such container") {
        return Err(error);
    }
    match action {
        "stop" | "remove" => Ok(true),
        _ => bail!("이미 삭제된 컨테이너라 작업할 수 없습니다. 목록을 새로 확인해 주세요."),
    }
}

/// Runs one container action and tells whether the container was already gone.
async fn act_on_container(id: &str, action: &str, log: &Log) -> Result<bool> {
    let gone = match engine::container_action(id, action, log).await {
        Ok(_) => false,
        Err(e) => settle_missing(action, e)?,
    };
    if gone {
        log(&format!("이미 삭제된 컨테이너입니다: {id}\n"));
    }
    Ok(gone)
}

/// Runs the job. A returned notice is something the person should know about a job that succeeded.
async fn execute(id: &str, kind: &str, p: &Value, log: &Log, slots: usize) -> Result<Option<&'static str>> {
    let mut notice = None;
    let long = || Opts::timeout(15 * 60).log(log);
    match kind {
        "installRuntime" => runtime::install(log).await?,
        "startRuntime" => runtime::start(log).await?,
        "stopRuntime" => runtime::stop(log).await?,
        "compactDisk" => crate::disk::compact_disk(log).await?,
        "startKubernetes" => runtime::start_kubernetes(log).await?,
        "stopKubernetes" => runtime::stop_kubernetes(log).await?,
        "installExtension" => install_extension(s(p, "image"), log).await?,
        "uninstallExtension" => uninstall_extension(s(p, "id"), log).await?,
        "createForward" => create_forward(p, log).await?,
        "stopForward" => stop_forward(s(p, "id"), log).await?,
        "removeForward" => remove_forward(s(p, "id"), log).await?,
        "registryLogin" => {
            ensure_credential_helper(log).await?;
            let opts = Opts::timeout(60).log(log).input(s(p, "password"));
            cli(
                &args([
                    "login",
                    s(p, "server"),
                    "--username",
                    s(p, "username"),
                    "--password-stdin",
                ]),
                opts,
            )
            .await?;
        }
        "registryLogout" => {
            cli(&args(["logout", s(p, "server")]), Opts::default().log(log)).await?;
        }
        "exportImage" => {
            let file = std::path::Path::new(s(p, "file"));
            if file.exists() {
                bail!("대상 파일이 이미 있습니다. 새 파일 이름을 지정해 주세요.");
            }
            if let Some(parent) = file.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let saved = cli(
                &args(["save", "-o", &wslpath(s(p, "file")).await?, s(p, "image")]),
                long(),
            )
            .await;
            if let Err(e) = saved {
                // The file did not exist before, so a partial one is ours, and it would refuse the next try.
                let _ = tokio::fs::remove_file(file).await;
                return Err(e);
            }
            log(&format!("이미지 저장 완료: {}\n", s(p, "file")));
        }
        "importImage" => {
            tokio::fs::metadata(s(p, "file")).await?;
            cli(&args(["load", "-i", &wslpath(s(p, "file")).await?]), long()).await?;
        }
        "scanImage" => scan_image(id, s(p, "image"), log).await?,
        "installCLI" => install_cli(log).await?,
        "containerAction" => {
            let action = s(p, "action");
            if let Some(ids) = p["ids"].as_array().filter(|a| !a.is_empty()) {
                let mut ok = 0usize;
                let mut failed = 0usize;
                use futures_util::{stream, StreamExt};
                let mut results = stream::iter(ids.iter().filter_map(Value::as_str))
                    .map(|cid| async move {
                        (cid, act_on_container(cid, action, log).await)
                    })
                    .buffer_unordered(slots);
                while let Some((cid, result)) = results.next().await {
                    match result {
                        Ok(gone) => {
                            ok += 1;
                            if gone {
                                notice = Some(ALREADY_GONE);
                            }
                        }
                        Err(e) => {
                            failed += 1;
                            log(&format!("컨테이너 {action} 실패 ({cid}): {e}\n"));
                        }
                    }
                }
                log(&format!("컨테이너 일괄 {action} 완료: 성공 {ok}개, 실패 {failed}개.\n"));
                if failed > 0 {
                    bail!("컨테이너 작업 성공 {ok}개, 실패 {failed}개. 로그를 확인해 주세요.");
                }
            } else if act_on_container(s(p, "id"), action, log).await? {
                notice = Some(ALREADY_GONE);
            }
        }
        "pullImage" => {
            cli(&args(["pull", s(p, "image")]), long()).await?;
        }
        "pushImage" => {
            cli(&args(["push", s(p, "image")]), long()).await?;
        }
        "removeImage" => {
            cli(&args(["image", "rm", s(p, "id")]), Opts::default().log(log)).await?;
        }
        "tagImage" => {
            cli(
                &args(["tag", s(p, "id"), s(p, "target")]),
                Opts::default().log(log),
            )
            .await?;
        }
        "createVolume" => {
            cli(
                &args(["volume", "create", s(p, "name")]),
                Opts::default().log(log),
            )
            .await?;
        }
        "removeVolume" => {
            cli(
                &args(["volume", "rm", s(p, "name")]),
                Opts::default().log(log),
            )
            .await?;
        }
        "createNetwork" => {
            cli(
                &args(["network", "create", s(p, "name")]),
                Opts::default().log(log),
            )
            .await?;
        }
        "removeNetwork" => {
            cli(
                &args(["network", "rm", s(p, "id")]),
                Opts::default().log(log),
            )
            .await?;
        }
        "pruneResources" => {
            log("미사용 리소스 정리를 시작합니다.\n");
            // 1. 잠금 설정된 컨테이너 목록 확인
            // 잠금 목록을 읽지 못하면 보호할 컨테이너를 알 수 없으므로 아무것도 삭제하지 않는다.
            let mut locks = load_container_locks().await?;
            let mut failures = 0;
            if let Some(keep) = p["keepContainers"].as_array() {
                for k in keep {
                    if let Some(s) = k.as_str() {
                        locks.insert(s.to_string());
                    }
                }
            }

            // 2. 현재 컨테이너 목록 조회 및 중지된 컨테이너 정리 (잠금 설정 제외)
            let containers = engine::list("containers").await?;
            let mut removed_containers = 0;
            let mut preserved_containers = 0;
            if let Some(list) = containers.as_array() {
                for c in list {
                    let id = c["Id"].as_str().unwrap_or_default();
                    let name = c["Names"][0].as_str().unwrap_or(id).trim_start_matches('/');
                    let running = c["State"] == "running"
                        || c["Status"].as_str().is_some_and(|s| s.starts_with("Up"));
                    if !running {
                        if is_container_locked(&locks, c) {
                            log(&format!("잠금 설정된 컨테이너 보존: {name}\n"));
                            preserved_containers += 1;
                        } else {
                            log(&format!("중지된 컨테이너 삭제: {name}\n"));
                            if let Err(e) = engine::container_action(id, "remove", log).await {
                                failures += 1;
                                log(&format!("컨테이너 삭제 실패 ({name}): {e}\n"));
                            } else {
                                removed_containers += 1;
                            }
                        }
                    }
                }
            }
            log(&format!(
                "컨테이너 정리 완료 (삭제: {removed_containers}개, 잠금 보존: {preserved_containers}개)\n"
            ));

            // 3. 컨테이너가 없는 프로젝트(소속 컨테이너 0개) 정리
            let current_containers = engine::list("containers").await?;
            let project_list = projects::list_projects(&current_containers).await?;
            let mut removed_projects = 0;
            for proj in project_list {
                let members = projects::members(&current_containers, &proj.name);
                if members.is_empty() {
                    let is_project_locked = locks.contains(&format!("project:{}", proj.name))
                        || locks.contains(&proj.name);
                    if is_project_locked {
                        log(&format!("잠금 설정된 프로젝트 보존: {}\n", proj.name));
                        continue;
                    }
                    log(&format!("컨테이너 없는 프로젝트 정리: {}\n", proj.name));
                    if let Err(e) = projects::forget_project(&proj.name, &current_containers).await {
                        failures += 1;
                        log(&format!("프로젝트 정리 실패 ({}): {e}\n", proj.name));
                    } else {
                        removed_projects += 1;
                    }
                }
            }
            if removed_projects > 0 {
                log(&format!("컨테이너 없는 프로젝트 정리 완료 ({removed_projects}개 삭제)\n"));
            }

            // 4. 미사용 네트워크 정리
            if let Err(e) = cli(&args(["network", "prune", "-f"]), long()).await {
                failures += 1;
                log(&format!("네트워크 정리 오류: {e}\n"));
            } else {
                log("미사용 네트워크 정리 완료.\n");
            }

            // 5. 미사용 이미지 정리 (all 옵션 적용)
            let mut img_args = vec!["image".to_string(), "prune".to_string(), "-f".to_string()];
            if p["all"] == true {
                img_args.push("-a".to_string());
            }
            if let Err(e) = cli(&args(img_args), long()).await {
                failures += 1;
                log(&format!("이미지 정리 오류: {e}\n"));
            } else {
                log("미사용 이미지 정리 완료.\n");
            }

            // 6. 볼륨 정리 (요청된 경우)
            if p["volumes"] == true {
                if let Err(e) = cli(&args(["volume", "prune", "-f"]), long()).await {
                    failures += 1;
                    log(&format!("볼륨 정리 오류: {e}\n"));
                } else {
                    log("미사용 볼륨 정리 완료.\n");
                }
            }

            if failures > 0 {
                bail!("미사용 리소스 정리 중 {failures}건이 실패했습니다. 로그를 확인해 주세요.");
            }
            log("미사용 리소스 정리(Prune) 완료.\n");
        }
        "pruneImages" => {
            if let Some(ids) = p["ids"].as_array().filter(|a| !a.is_empty()) {
                let mut ok = 0usize;
                let mut failed = 0usize;
                for item in ids {
                    let Some(img) = item.as_str() else { continue };
                    match cli(&args(["image", "rm", img]), Opts::default().log(log)).await {
                        Ok(_) => ok += 1,
                        Err(e) => {
                            failed += 1;
                            log(&format!("이미지 삭제 실패 ({img}): {e}\n"));
                        }
                    }
                }
                log(&format!("선택한 미사용 이미지 정리 완료: 삭제 {ok}개, 실패 {failed}개.\n"));
            } else {
                cli(&args(["image", "prune", "-a", "-f"]), long()).await?;
                log("미사용 이미지 정리 완료.\n");
            }
        }
        "pruneVolumes" => {
            if let Some(ids) = p["ids"].as_array().filter(|a| !a.is_empty()) {
                let mut ok = 0usize;
                let mut failed = 0usize;
                for item in ids {
                    let Some(vol) = item.as_str() else { continue };
                    match cli(&args(["volume", "rm", vol]), Opts::default().log(log)).await {
                        Ok(_) => ok += 1,
                        Err(e) => {
                            failed += 1;
                            log(&format!("볼륨 삭제 실패 ({vol}): {e}\n"));
                        }
                    }
                }
                log(&format!("선택한 미사용 볼륨 정리 완료: 삭제 {ok}개, 실패 {failed}개.\n"));
            } else {
                cli(&args(["volume", "prune", "-f"]), long()).await?;
                log("미사용 볼륨 정리 완료.\n");
            }
        }
        "pruneNetworks" => {
            if let Some(ids) = p["ids"].as_array().filter(|a| !a.is_empty()) {
                let mut ok = 0usize;
                let mut failed = 0usize;
                for item in ids {
                    let Some(net) = item.as_str() else { continue };
                    match cli(&args(["network", "rm", net]), Opts::default().log(log)).await {
                        Ok(_) => ok += 1,
                        Err(e) => {
                            failed += 1;
                            log(&format!("네트워크 삭제 실패 ({net}): {e}\n"));
                        }
                    }
                }
                log(&format!("선택한 미사용 네트워크 정리 완료: 삭제 {ok}개, 실패 {failed}개.\n"));
            } else {
                cli(&args(["network", "prune", "-f"]), long()).await?;
                log("미사용 네트워크 정리 완료.\n");
            }
        }
        "createContainer" => create_container(p, log).await?,
        "updateContainer" => update_container(id, p, log).await?,
        "buildImage" => {
            let context = std::path::absolute(s(p, "context"))?;
            if !tokio::fs::metadata(&context).await?.is_dir() {
                bail!("빌드 context는 폴더여야 합니다.");
            }
            let target = wslpath(&context.to_string_lossy()).await?;
            let dockerfile = format!("{target}/{}", s(p, "dockerfile"));
            cli(
                &args(["build", "-f", &dockerfile, "-t", s(p, "tag"), &target]),
                Opts::timeout(30 * 60).log(log),
            )
            .await?;
        }
        "compose" => {
            let value: serde_yaml::Value = serde_yaml::from_str(s(p, "yaml"))?;
            if !value.get("services").is_some_and(|v| v.is_mapping()) {
                bail!("Compose services 정의를 확인해 주세요.");
            }
            save_managed_project(s(p, "name"), s(p, "yaml")).await?;
            log("compose.yaml을 저장했습니다.\n");
            if p["action"] == "up" {
                let containers = engine::list("containers").await?;
                projects::compose(
                    &find_project(s(p, "name"), &containers).await?,
                    &args(["up", "--detach"]),
                    log,
                )
                .await?;
            }
        }
        "project" => {
            let (name, action) = (s(p, "name"), s(p, "action"));
            if action == "delete" {
                projects::delete_project(name, log).await?;
                return Ok(notice);
            }
            let containers = engine::list("containers").await?;
            let project = find_project(name, &containers).await?;
            if project.files_found {
                let extra = match action {
                    "up" => args(["up", "--detach"]),
                    "down" => args(["down"]),
                    other => args([other]),
                };
                projects::compose(&project, &extra, log).await?;
            } else if ["start", "stop", "restart"].contains(&action) {
                // Without the compose file only the existing containers can be driven.
                log("compose 파일이 없어 컨테이너를 직접 제어합니다.\n");
                for c in containers
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| projects::label(c, LABEL_PROJECT) == Some(name))
                {
                    engine::container_action(c["Id"].as_str().unwrap_or_default(), action, log)
                        .await?;
                }
            } else {
                bail!("compose 파일을 찾을 수 없어 이 작업을 실행할 수 없습니다.");
            }
        }
        "deleteProject" => projects::delete_project(s(p, "name"), log).await?,
        "kubeApply" => {
            for document in serde_yaml::Deserializer::from_str(s(p, "yaml")) {
                serde_yaml::Value::deserialize(document)?;
            }
            require_ready().await?;
            wsl(
                &kubectl(&["apply", "-f", "-"]),
                Opts::timeout(120).log(log).input(s(p, "yaml")),
            )
            .await?;
        }
        "kubeDelete" => {
            require_ready().await?;
            let cmd = kubectl(&[
                "-n",
                s(p, "namespace"),
                "delete",
                s(p, "kind"),
                s(p, "name"),
                "--timeout=60s",
            ]);
            wsl(&cmd, Opts::timeout(90).log(log)).await?;
        }
        "snapshot" => runtime::snapshot(s(p, "name"), log).await?,
        "deleteSnapshot" => {
            runtime::delete_snapshot(s(p, "id")).await?;
        }
        "restoreSnapshot" => restore_snapshot(s(p, "id"), log).await?,
        _ => bail!("Unknown job"),
    }
    Ok(notice)
}

async fn create_container(p: &Value, log: &Log) -> Result<()> {
    let mut a = container_create_args(p).await?;
    a[0] = "run".into();
    a.insert(1, "-d".into());
    cli(&a, Opts::timeout(15 * 60).log(log)).await?;
    Ok(())
}

async fn container_create_args(p: &Value) -> Result<Vec<String>> {
    let mut a = args(["create", "--restart", s(p, "restart")]);
    if let Some(name) = p["name"].as_str() {
        a.extend(["--name".into(), name.into()]);
    }
    if let Some(nano_cpus) = p["nanoCpus"].as_i64().filter(|value| *value > 0) {
        a.extend([
            "--cpus".into(),
            format!("{}", nano_cpus as f64 / 1_000_000_000.0),
        ]);
    }
    if let Some(memory) = p["memory"].as_i64().filter(|value| *value > 0) {
        a.extend(["--memory".into(), memory.to_string()]);
    }
    for port in p["ports"].as_array().into_iter().flatten() {
        let host_ip = port["hostIp"].as_str().unwrap_or("127.0.0.1");
        a.extend([
            "-p".into(),
            format!(
                "{host_ip}:{}:{}/{}",
                port["host"],
                port["container"],
                s(port, "protocol")
            ),
        ]);
    }
    for env in p["env"].as_array().into_iter().flatten() {
        a.extend(["-e".into(), env.as_str().unwrap_or_default().into()]);
    }
    for m in p["mounts"].as_array().into_iter().flatten() {
        let (source, target) = (s(m, "source"), s(m, "target"));
        if source.contains(',') || target.contains(',') {
            bail!("마운트 경로에는 쉼표를 사용할 수 없습니다.");
        }
        if remote_target() && windows_path(source) {
            bail!("원격 엔진의 Linux 마운트 경로를 입력해 주세요.");
        }
        check_mount_source(source)?;
        let source = if !source.starts_with('/') && windows_path(source) {
            wslpath(source).await?
        } else {
            source.to_string()
        };
        let kind = if source.starts_with('/') || windows_path(&source) {
            "bind"
        } else {
            "volume"
        };
        let readonly = if m["readOnly"] == true {
            ",readonly"
        } else {
            ""
        };
        a.extend([
            "--mount".into(),
            format!("type={kind},source={source},target={target}{readonly}"),
        ]);
    }
    a.push(s(p, "image").into());
    a.extend(
        p["command"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| c.as_str().unwrap_or_default().to_string()),
    );
    Ok(a)
}

async fn update_container(job_id: &str, p: &Value, log: &Log) -> Result<()> {
    // Checked before the old container is stopped and renamed, so a bad path changes nothing.
    if !remote_target() {
        for m in p["mounts"].as_array().into_iter().flatten() {
            check_mount_source(s(m, "source"))?;
        }
    }
    let inspected = engine::inspect("containers", s(p, "id")).await?;
    let inspect = inspected
        .as_array()
        .and_then(|items| items.first())
        .unwrap_or(&inspected);
    let labels = inspect["Config"]["Labels"].as_object();
    if let (Some(project_name), Some(service_name)) = (
        labels
            .and_then(|labels| labels.get(LABEL_PROJECT))
            .and_then(Value::as_str),
        labels
            .and_then(|labels| labels.get(LABEL_SERVICE))
            .and_then(Value::as_str),
    ) {
        let images = engine::list("images").await?;
        if projects::compose_identity_set_at_create(inspect, &images) {
            let containers = engine::list("containers").await?;
            let project = find_project(project_name, &containers).await?;
            if !project.files_found {
                bail!("Compose 원본 파일을 찾을 수 없어 설정을 변경할 수 없습니다.");
            }
            projects::update_service(&project, service_name, p, log).await?;
            log("Compose 서비스 설정 변경 완료.\n");
            return Ok(());
        }
    }

    // What the old image itself sets; None when that image is gone.
    let image = engine::inspect("images", s(inspect, "Image")).await.ok();
    let image_config = image.as_ref().map(|i| &i.get(0).unwrap_or(i)["Config"]).unwrap_or(&Value::Null);
    let unsupported = unsupported_settings(inspect, image_config);
    if !unsupported.is_empty() {
        bail!(
            "이 컨테이너는 편집 화면에서 보존할 수 없는 고급 설정을 사용합니다: {}. Compose 파일이나 Docker CLI에서 변경해 주세요.",
            unsupported.join(", ")
        );
    }

    let old_id = s(inspect, "Id");
    let original_name = s(inspect, "Name").trim_start_matches('/');
    if original_name.is_empty() || old_id.is_empty() {
        bail!("기존 컨테이너 이름을 확인할 수 없습니다.");
    }
    let requested_name = p["name"].as_str().filter(|name| !name.is_empty()).unwrap_or(original_name);
    let containers = engine::list("containers").await?;
    if requested_name != original_name && name_taken(&containers, requested_name, old_id) {
        bail!("{requested_name} 이름을 다른 컨테이너가 사용하고 있습니다. 다른 이름을 입력해 주세요.");
    }
    let was_locked = is_container_locked(&load_container_locks().await?, &json!({ "Id": old_id, "Names": [original_name] }));
    let was_running = inspect["State"]["Running"].as_bool().unwrap_or(false);
    let was_paused = inspect["State"]["Paused"].as_bool().unwrap_or(false);
    let suffix: String = job_id.chars().take(8).collect();
    let backup_name = format!("{original_name}.naru-backup-{suffix}");

    // The new container is made first, beside the old one: a missing image, a bad path or a refused option ends
    // here with the old container untouched and still running.
    let mut create_input = without_image_defaults(p, inspect, image_config);
    create_input["name"] = format!("{requested_name}.naru-new-{suffix}").into();
    let mut create_args = container_create_args(&create_input).await?;
    preserve_settings(&mut create_args, &create_input, inspect, image_config);
    log("새 설정으로 컨테이너를 만듭니다.\n");
    let created = cli(&create_args, Opts::timeout(15 * 60).log(log)).await?;
    // Everything below names containers by id, so nothing but these two can be changed or removed.
    let new_id = created.lines().last().unwrap_or_default().trim().to_string();
    if new_id.len() < 12 || !new_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("새 컨테이너 id를 확인할 수 없습니다: {created}");
    }
    let step = |words: &[&str]| {
        let words = args(words.iter().copied());
        async move { cli(&words, Opts::timeout(60).log(log)).await }
    };

    let apply = async {
        if was_paused {
            step(&["unpause", old_id]).await?;
        }
        if was_running {
            log("기존 컨테이너를 중지합니다.\n");
            step(&["stop", "--time", "10", old_id]).await?;
        }
        step(&["rename", old_id, &backup_name]).await?;
        log(&format!("기존 컨테이너 임시 보관: {backup_name}\n"));
        step(&["rename", &new_id, requested_name]).await?;
        // A stopped container is started too when the change was made to get it running.
        if was_running || p["start"] == true {
            step(&["start", &new_id]).await?;
            if was_paused {
                step(&["pause", &new_id]).await?;
            }
        }
        anyhow::Ok(())
    }
    .await;
    if let Err(error) = apply {
        log("새 설정 적용 실패, 기존 컨테이너를 복구합니다.\n");
        let restored = async {
            if let Err(e) = step(&["rm", "-f", &new_id]).await {
                log(&format!("새 컨테이너 정리 실패: {e}\n"));
            }
            let now = engine::inspect("containers", old_id).await?;
            let now = now.get(0).unwrap_or(&now);
            if s(now, "Name").trim_start_matches('/') != original_name {
                step(&["rename", old_id, original_name]).await?;
            }
            if was_running && now["State"]["Running"] != true {
                step(&["start", old_id]).await?;
            }
            if was_paused && now["State"]["Paused"] != true {
                step(&["pause", old_id]).await?;
            }
            anyhow::Ok(())
        }
        .await;
        match restored {
            Ok(()) => bail!("설정 적용에 실패하여 기존 컨테이너를 복구했습니다: {error}"),
            Err(e) => bail!(
                "설정 적용에 실패했고 기존 컨테이너도 자동으로 복구하지 못했습니다. {original_name} 또는 {backup_name} 이름의 컨테이너를 확인해 주세요.\n적용 오류: {error}\n복구 오류: {e}"
            ),
        }
    }
    if was_locked {
        // The lock may be kept by the old id, which is about to go.
        if let Err(e) = batch_set_container_locks(&[new_id, requested_name.to_string()], true).await {
            log(&format!("정리 잠금을 새 컨테이너로 옮기지 못했습니다: {e}\n"));
        }
    }
    // The change is done; a leftover backup is worth a line in the log, not a failed job.
    if let Err(e) = step(&["rm", old_id]).await {
        log(&format!("이전 컨테이너({backup_name})를 삭제하지 못했습니다. 직접 삭제해 주세요: {e}\n"));
    }
    log("컨테이너 설정 변경 완료.\n");
    Ok(())
}

/// Whether a container other than `own_id` has this name.
fn name_taken(containers: &Value, name: &str, own_id: &str) -> bool {
    containers.as_array().into_iter().flatten().any(|c| {
        let id = s(c, "Id");
        let own = !id.is_empty() && own_id.starts_with(id);
        !own && c["Names"].as_array().into_iter().flatten().any(|n| n.as_str().is_some_and(|n| n.trim_start_matches('/') == name))
    })
}

/// Settings the edit screen neither shows nor carries over. Recreating would drop them without a word.
fn unsupported_settings(inspect: &Value, image: &Value) -> Vec<&'static str> {
    let (host, config) = (&inspect["HostConfig"], &inspect["Config"]);
    let mut found = vec![];
    for (key, label) in [
        ("Privileged", "privileged"),
        ("ReadonlyRootfs", "읽기 전용 루트 파일시스템"),
        ("AutoRemove", "자동 삭제"),
        ("Init", "init 프로세스"),
    ] {
        if host[key] == true {
            found.push(label);
        }
    }
    for (key, label) in [
        ("CapAdd", "추가 capability"),
        ("CapDrop", "제거 capability"),
        ("Devices", "장치 연결"),
        ("DeviceRequests", "GPU 또는 장치 요청"),
        ("SecurityOpt", "보안 옵션"),
        ("Ulimits", "ulimit"),
        ("ExtraHosts", "추가 호스트"),
        ("Links", "컨테이너 링크"),
        ("GroupAdd", "추가 그룹"),
        ("Dns", "DNS"),
        ("DnsSearch", "DNS 검색 도메인"),
        ("DnsOptions", "DNS 옵션"),
    ] {
        if host[key].as_array().is_some_and(|items| !items.is_empty()) {
            found.push(label);
        }
    }
    for (key, label) in [("Tmpfs", "tmpfs"), ("Sysctls", "sysctl")] {
        if host[key].as_object().is_some_and(|items| !items.is_empty()) {
            found.push(label);
        }
    }
    if host["LogConfig"]["Config"].as_object().is_some_and(|items| !items.is_empty()) {
        found.push("로그 옵션");
    }
    for (key, label) in [("PidMode", "PID 네임스페이스"), ("UTSMode", "UTS 네임스페이스"), ("CgroupParent", "cgroup"), ("CpusetCpus", "CPU 지정")] {
        if !s(host, key).is_empty() {
            found.push(label);
        }
    }
    if !["", "private", "shareable"].contains(&s(host, "IpcMode")) {
        found.push("IPC 네임스페이스");
    }
    // 64 MiB is what the engine gives every container.
    if !matches!(host["ShmSize"].as_i64(), None | Some(0 | 67_108_864)) {
        found.push("공유 메모리 크기");
    }
    if host["PidsLimit"].as_i64().is_some_and(|n| n > 0) || host["CpuShares"].as_i64().is_some_and(|n| n > 0) {
        found.push("프로세스 수 또는 CPU 비중 제한");
    }
    if config["Tty"] == true || config["OpenStdin"] == true {
        found.push("대화형 입출력");
    }
    let differs = |key: &str| !config[key].is_null() && config[key] != image[key];
    if differs("Healthcheck") {
        found.push("상태 확인 명령");
    }
    let set = |v: &Value| v.as_array().is_some_and(|parts| !parts.is_empty());
    if set(&image["Entrypoint"]) && !set(&config["Entrypoint"]) {
        found.push("비운 entrypoint");
    }
    if differs("StopSignal") || !config["StopTimeout"].is_null() {
        found.push("중지 신호 또는 대기 시간");
    }
    if inspect["Mounts"].as_array().into_iter().flatten().any(|m| !matches!(m["Type"].as_str(), None | Some("bind" | "volume"))) {
        found.push("특수 마운트");
    }
    // The form edits one variable per line, so such a value would come back cut into pieces.
    let image_env = image["Env"].as_array();
    if config["Env"].as_array().into_iter().flatten().any(|line| {
        line.as_str().is_some_and(|l| l.contains(['\n', '\r'])) && image_env.is_none_or(|env| !env.contains(line))
    }) {
        found.push("여러 줄 환경 변수");
    }
    if let Some(networks) = inspect["NetworkSettings"]["Networks"].as_object() {
        if networks.len() > 1 {
            found.push("다중 네트워크 연결");
        }
        if networks.values().any(|n| !s(&n["IPAMConfig"], "IPv4Address").is_empty() || !s(&n["IPAMConfig"], "IPv6Address").is_empty()) {
            found.push("고정 IP 주소");
        }
    }
    found.dedup();
    found
}

/// The form shows the container's full environment and command, including what its image had put there. Those
/// parts are left to the image again, so a newer image brings its own versions of them.
fn without_image_defaults(p: &Value, inspect: &Value, image: &Value) -> Value {
    let mut input = p.clone();
    if let (Some(env), Some(defaults)) = (input["env"].as_array_mut(), image["Env"].as_array()) {
        env.retain(|line| !defaults.contains(line));
    }
    let entrypoint_is_default = inspect["Config"]["Entrypoint"] == image["Entrypoint"];
    if !image.is_null() && entrypoint_is_default && input["command"] == image["Cmd"] {
        input["command"] = json!([]);
    }
    input
}

/// Carries over what the edit screen does not show, except values the image sets by itself.
fn preserve_settings(create_args: &mut Vec<String>, p: &Value, inspect: &Value, image: &Value) {
    let (host, config) = (&inspect["HostConfig"], &inspect["Config"]);
    let custom = |key: &str| (image.is_null() || config[key] != image[key]).then(|| s(config, key)).filter(|v| !v.is_empty());
    let mut options = vec![];
    let mut option = |name: &str, value: &str| options.extend([name.to_string(), value.to_string()]);
    if let Some(workdir) = custom("WorkingDir") {
        option("--workdir", workdir);
    }
    if let Some(user) = custom("User") {
        option("--user", user);
    }
    let network = s(host, "NetworkMode");
    // By default the hostname is the start of the container's own id, and the new container has its own.
    let hostname = s(config, "Hostname");
    let own_hostname = !hostname.is_empty() && !s(inspect, "Id").starts_with(hostname);
    if own_hostname && !network.starts_with("container:") && network != "host" {
        option("--hostname", hostname);
    }
    if !["", "default", "bridge"].contains(&network) {
        option("--network", network);
        let aliases = inspect["NetworkSettings"]["Networks"][network]["Aliases"].as_array();
        for alias in aliases.into_iter().flatten().filter_map(Value::as_str) {
            if !s(inspect, "Id").starts_with(alias) {
                option("--network-alias", alias);
            }
        }
    }
    for (key, value) in config["Labels"].as_object().into_iter().flatten() {
        if let Some(text) = value.as_str().filter(|_| image["Labels"].get(key) != Some(value)) {
            option("--label", &format!("{key}={text}"));
        }
    }
    let mut extra_command = vec![];
    if image.is_null() || config["Entrypoint"] != image["Entrypoint"] {
        let mut parts = config["Entrypoint"].as_array().into_iter().flatten().filter_map(Value::as_str);
        if let Some(program) = parts.next() {
            option("--entrypoint", program);
            // The option takes one word; the rest runs the same as the first words of the command.
            extra_command.extend(parts.map(String::from));
        }
    }
    let retries = host["RestartPolicy"]["MaximumRetryCount"].as_i64().unwrap_or(0);
    if retries > 0 && s(p, "restart") == "on-failure" && s(&host["RestartPolicy"], "Name") == "on-failure" {
        if let Some(policy) = create_args.iter_mut().find(|a| *a == "on-failure") {
            *policy = format!("on-failure:{retries}");
        }
    }
    let command_len = p["command"].as_array().map_or(0, Vec::len);
    if !extra_command.is_empty() {
        let at = create_args.len() - command_len;
        create_args.splice(at..at, extra_command);
    }
    create_args.splice(1..1, options);
}

async fn scan_image(id: &str, image: &str, log: &Log) -> Result<()> {
    require_ready().await?;
    if wsl(
        &args(["test", "-x", "/usr/local/bin/trivy"]),
        Opts::default(),
    )
    .await
    .is_err()
    {
        let tar = data().join("cache").join("trivy_0.72.0_Linux-64bit.tar.gz");
        download_verified(TRIVY_URL, &tar, TRIVY_SHA256, log).await?;
        let linux = wslpath(&tar.to_string_lossy()).await?;
        wsl(
            &args(["tar", "-xzf", &linux, "-C", "/usr/local/bin", "trivy"]),
            Opts::default(),
        )
        .await?;
    }
    let input = format!("/var/lib/naru/scan-{id}.tar");
    let result = async {
        cli(
            &args(["save", "-o", &input, image]),
            Opts::timeout(15 * 60).log(log),
        )
        .await?;
        let scans = data().join("scans");
        tokio::fs::create_dir_all(&scans).await?;
        let report_file = scans.join(format!("{id}.json"));
        let output = wslpath(&report_file.to_string_lossy()).await?;
        wsl(
            &args([
                "/usr/local/bin/trivy",
                "image",
                "--input",
                &input,
                "--scanners",
                "vuln",
                "--format",
                "json",
                "--output",
                &output,
            ]),
            Opts::timeout(15 * 60).log(log),
        )
        .await?;
        let report: Value = read_json(&report_file, None).await?;
        let mut counts = serde_json::Map::new();
        for r in report["Results"].as_array().into_iter().flatten() {
            for v in r["Vulnerabilities"].as_array().into_iter().flatten() {
                let severity = s(v, "Severity").to_string();
                let n = counts.get(&severity).and_then(Value::as_u64).unwrap_or(0) + 1;
                counts.insert(severity, n.into());
            }
        }
        log(&serde_json::to_string_pretty(
            &json!({ "image": image, "severityCounts": counts, "report": report_file }),
        )?);
        anyhow::Ok(())
    }
    .await;
    let _ = wsl(&args(["rm", "-f", &input]), Opts::default()).await;
    result
}

async fn install_cli(log: &Log) -> Result<()> {
    let bin = data().join("bin");
    tokio::fs::create_dir_all(&bin).await?;
    let mut provenance = vec![];
    for name in ["docker", "kubectl", "helm", "compose", "buildx", "wincred"] {
        let dest = ensure_windows_tool(name, log).await?;
        provenance.push(json!({ "tool": name, "sha256": sha256(&dest).await?, "source": "Official checksum-verified release" }));
    }
    atomic_json(&bin.join("provenance.json"), &provenance).await?;
    let plugins = bin.join("cli-plugins").to_string_lossy().into_owned();
    let config_dir = data().join("docker");
    tokio::fs::create_dir_all(&config_dir).await?;
    let mut naru_config: Value =
        read_json(&config_dir.join("config.json"), Some(json!({}))).await?;
    naru_config["cliPluginsExtraDirs"] = json!([plugins]);
    naru_config["credsStore"] = "wincred".into();
    atomic_json(&config_dir.join("config.json"), &naru_config).await?;
    let user_dir = user_docker_config();
    let mut user: Value = read_json(&user_dir.join("config.json"), Some(json!({}))).await?;
    let mut dirs: Vec<Value> = user["cliPluginsExtraDirs"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !dirs.iter().any(|d| d.as_str() == Some(plugins.as_str())) {
        dirs.push(plugins.clone().into());
    }
    user["cliPluginsExtraDirs"] = dirs.into();
    atomic_json(&user_dir.join("config.json"), &user).await?;
    sync_cli_proxies().await?;
    let docker = bin.join("docker.exe").to_string_lossy().into_owned();
    let config = user_dir.to_string_lossy().into_owned();
    let (context, host) = ("naru", "host=npipe:////./pipe/naru_engine");
    let listed = command(
        &docker,
        &args([
            "--config",
            &config,
            "context",
            "ls",
            "--format",
            "{{json .}}",
        ]),
        Opts::default(),
    )
    .await?;
    if !engine::lines(&listed)?.iter().any(|c| c["Name"] == context) {
        command(
            &docker,
            &args([
                "--config", &config, "context", "create", context, "--docker", host,
            ]),
            Opts::default().log(log),
        )
        .await?;
    }
    command(
        &docker,
        &args([
            "--config", &config, "context", "update", context, "--docker", host,
        ]),
        Opts::default().log(log),
    )
    .await?;
    command(
        &docker,
        &args(["--config", &config, "context", "use", context]),
        Opts::default().log(log),
    )
    .await?;
    let _ = tokio::fs::remove_file(bin.join("naru.cmd")).await;
    crate::tools::ensure_user_path(&bin, log).await?;
    let kubeconfig = data().join("kubeconfig.yaml");
    for tool in ["kubectl", "helm"] {
        let exe = bin.join(format!("{tool}.exe"));
        let script = format!(
            "@echo off\r\n\"{}\" --kubeconfig \"{}\" %*\r\n",
            exe.display(),
            kubeconfig.display()
        );
        tokio::fs::write(bin.join(format!("naru-{tool}.cmd")), script).await?;
    }
    log(&format!("Windows CLI 설치 완료: {}\nDocker 기본 context: {context}\ndocker ps\ndocker compose version\n", bin.display()));
    Ok(())
}

async fn restore_snapshot(id: &str, log: &Log) -> Result<()> {
    let dir = data().join("snapshots");
    let meta_path = dir.join(format!("{id}.json"));
    let meta: Value = read_json(&meta_path, None).await?;
    let tar = dir.join(format!("{id}.tar"));
    // Hold a read-only shared handle (no write/delete sharing) across hash verification and `wsl --import`
    // so no other process can modify, rename, or replace the tar archive between check and use (TOCTOU).
    #[cfg(windows)]
    let _tar_lock = {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
        crate::security::winacl::verify_path_owner_is_trusted(&tar)?;
        crate::security::winacl::verify_path_owner_is_trusted(&meta_path)?;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&tar)?
    };
    let actual_sha = sha256(&tar).await?;
    if Some(actual_sha.as_str()) != meta["sha256"].as_str() {
        bail!("스냅샷 검증 실패.");
    }
    let trust_path = runtime::snapshot_trust_file(id);
    if trust_path.exists() {
        let trusted = tokio::fs::read_to_string(&trust_path).await?;
        if trusted.trim() != actual_sha {
            bail!("스냅샷 신뢰 해시 검증에 실패했습니다.");
        }
    }
    // Checked while nothing has changed yet: settings from another version must not fail after the import.
    Settings::parse(meta["settings"].clone())?;
    runtime::stop(log).await?;
    // An ordinary snapshot, so the screen lists it to restore or delete later.
    let label = format!("복원 전 자동 백업: {}", s(&meta, "name").chars().take(60).collect::<String>());
    let backup_id = runtime::export_snapshot(&label, log).await?;
    let backup = dir.join(format!("{backup_id}.tar"));
    let location = data().join("wsl").to_string_lossy().into_owned();
    command(
        "wsl.exe",
        &args(["--unregister", DISTRO]),
        Opts::timeout(60).log(log),
    )
    .await?;
    let restored = async {
        command(
            "wsl.exe",
            &args([
                "--import",
                DISTRO,
                &location,
                &tar.to_string_lossy(),
                "--version",
                "2",
            ]),
            Opts::timeout(15 * 60).log(log),
        )
        .await?;
        save_settings(meta["settings"].clone()).await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = restored {
        log("복원 실패, 변경 전 배포판 복구를 시도합니다.\n");
        // The failed import may have registered the distribution, which would refuse the backup.
        if distributions(false).await.is_ok_and(|all| all.iter().any(|d| d == DISTRO)) {
            let _ = command("wsl.exe", &args(["--unregister", DISTRO]), Opts::timeout(60).log(log)).await;
        }
        let recovered = command(
            "wsl.exe",
            &args([
                "--import",
                DISTRO,
                &location,
                &backup.to_string_lossy(),
                "--version",
                "2",
            ]),
            Opts::timeout(15 * 60).log(log),
        )
        .await;
        return match recovered {
            Ok(_) => Err(e.context("스냅샷을 복원하지 못해 변경 전 배포판으로 되돌렸습니다")),
            Err(again) => bail!(
                "스냅샷을 복원하지 못했고 변경 전 배포판도 되돌리지 못했습니다. 백업 파일을 보관하고 있습니다: {}\n복원 오류: {e}\n복구 오류: {again}",
                backup.display()
            ),
        };
    }
    log(&format!(
        "스냅샷 복원 완료. 변경 전 백업: {}\n",
        backup.display()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_or_removing_a_container_that_is_gone_succeeds() {
        let missing = || anyhow::anyhow!("No such container: 42d8782e6027");
        for action in ["stop", "remove"] {
            assert!(settle_missing(action, missing()).is_ok_and(|gone| gone), "{action}");
        }
        assert!(settle_missing("start", missing()).is_err_and(|e| e.to_string().contains("이미 삭제된")));
        // Any other failure stays a failure.
        assert!(settle_missing("stop", anyhow::anyhow!("Docker API 응답 시간 초과")).is_err_and(|e| e.to_string().contains("시간 초과")));
    }

    fn plain() -> Value {
        json!({
            "Id": "0123456789abcdef", "Name": "/web",
            "Config": { "Image": "app:1", "Hostname": "0123456789ab", "Env": ["PATH=/bin", "MODE=dev"], "Cmd": ["serve"], "Entrypoint": ["/entry.sh"], "WorkingDir": "/app", "User": "", "Labels": { "from": "image", "mine": "yes" } },
            "HostConfig": { "NetworkMode": "bridge", "IpcMode": "private", "ShmSize": 67108864, "RestartPolicy": { "Name": "on-failure", "MaximumRetryCount": 3 } },
            "NetworkSettings": { "Networks": { "bridge": { "IPAMConfig": null } } },
            "Mounts": [{ "Type": "volume", "Name": "data" }]
        })
    }

    fn image_config() -> Value {
        json!({ "Env": ["PATH=/bin"], "Cmd": ["serve"], "Entrypoint": ["/entry.sh"], "WorkingDir": "/app", "Labels": { "from": "image" } })
    }

    #[test]
    fn recreating_refuses_settings_it_would_lose() {
        assert!(unsupported_settings(&plain(), &image_config()).is_empty());
        for (pointer, value) in [
            ("Dns", json!(["1.1.1.1"])),
            ("Sysctls", json!({ "net.core.somaxconn": "1024" })),
            ("ShmSize", json!(1_073_741_824_i64)),
            ("PidMode", json!("host")),
            ("IpcMode", json!("host")),
            ("Init", json!(true)),
            ("PidsLimit", json!(100)),
        ] {
            let mut inspect = plain();
            inspect["HostConfig"][pointer] = value;
            assert_eq!(unsupported_settings(&inspect, &image_config()).len(), 1, "{pointer}");
        }
        let mut inspect = plain();
        inspect["Config"]["Healthcheck"] = json!({ "Test": ["CMD", "true"] });
        inspect["Config"]["Env"] = json!(["KEY=one\ntwo"]);
        inspect["Config"]["Entrypoint"] = Value::Null;
        inspect["Mounts"] = json!([{ "Type": "tmpfs", "Destination": "/tmp" }]);
        inspect["NetworkSettings"]["Networks"]["bridge"]["IPAMConfig"] = json!({ "IPv4Address": "172.20.0.9" });
        assert_eq!(unsupported_settings(&inspect, &image_config()).len(), 5);
    }

    #[test]
    fn recreating_leaves_image_defaults_to_the_new_image() {
        let input = json!({ "image": "app:2", "restart": "on-failure", "env": ["PATH=/bin", "MODE=prod"], "command": ["serve"] });
        let input = without_image_defaults(&input, &plain(), &image_config());
        assert_eq!(input["env"], json!(["MODE=prod"]));
        assert_eq!(input["command"], json!([]));

        let mut created = args(["create", "--restart", "on-failure", "app:2"]);
        preserve_settings(&mut created, &input, &plain(), &image_config());
        // Only the container's own label and the retry count remain; the old id-based hostname is not kept.
        assert_eq!(created, args(["create", "--label", "mine=yes", "--restart", "on-failure:3", "app:2"]));
    }

    #[test]
    fn a_custom_entrypoint_keeps_all_its_words() {
        let mut inspect = plain();
        inspect["Config"]["Entrypoint"] = json!(["sh", "-c", "run"]);
        inspect["Config"]["Hostname"] = "db".into();
        inspect["HostConfig"]["NetworkMode"] = "app-net".into();
        inspect["NetworkSettings"]["Networks"] = json!({ "app-net": { "Aliases": ["db.local", "0123456789ab"] } });
        let input = json!({ "image": "app:1", "restart": "no", "command": ["x"] });
        let mut created = args(["create", "--restart", "no", "app:1", "x"]);
        preserve_settings(&mut created, &input, &inspect, &image_config());
        let joined = created.join(" ");
        assert!(joined.ends_with("--entrypoint sh --restart no app:1 -c run x"), "{joined}");
        assert!(joined.contains("--hostname db --network app-net --network-alias db.local --label"), "{joined}");
        assert!(!joined.contains("0123456789ab"), "{joined}");
    }

    #[test]
    fn a_taken_name_is_found_but_not_the_containers_own() {
        let all = json!([{ "Id": "0123456789ab", "Names": ["/web"] }, { "Id": "ffff", "Names": ["/other"] }]);
        assert!(name_taken(&all, "other", "0123456789abcdef"));
        assert!(!name_taken(&all, "web", "0123456789abcdef"));
        assert!(!name_taken(&all, "free", "0123456789abcdef"));
    }
}
