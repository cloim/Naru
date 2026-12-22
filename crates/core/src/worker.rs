//! A job worker process: `naru --worker <id>` runs one persisted job and records how it ended.
use crate::containers::{is_container_locked, load_container_locks};
use crate::context::{remote_target, with_target, Target};
use crate::engine::{self, cli, close_remote_connections};
use crate::extensions::{install_extension, uninstall_extension};
use crate::forwarding::{create_forward, remove_forward, stop_forward};
use crate::jobs::{assert_job_target, jobs_dir, now, validate_job};
use crate::projects::{self, find_project, save_managed_project, LABEL_PROJECT, LABEL_SERVICE};
use crate::registry::ensure_credential_helper;
use crate::runner::{args, command, wsl, Log, Opts};
use crate::runtime::{self, download, kubectl, require_ready, sha256};
use crate::state::{atomic_json, data, read_json, save_settings, DISTRO};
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
    let result: Result<()> = with_target(target, async {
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
        Ok(()) => {
            job["state"] = "succeeded".into();
            0
        }
        Err(e) => {
            log(&format!("\n오류: {e}\n"));
            job["state"] = "failed".into();
            job["error"] = e.to_string().into();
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
    Regex::new(r"^[a-zA-Z]:[\\/]").unwrap().is_match(value)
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

async fn execute(id: &str, kind: &str, p: &Value, log: &Log, slots: usize) -> Result<()> {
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
            tokio::fs::create_dir_all(file.parent().unwrap()).await?;
            cli(
                &args(["save", "-o", &wslpath(s(p, "file")).await?, s(p, "image")]),
                long(),
            )
            .await?;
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
                        (cid, engine::container_action(cid, action, log).await)
                    })
                    .buffer_unordered(slots);
                while let Some((cid, result)) = results.next().await {
                    match result {
                        Ok(_) => ok += 1,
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
            } else {
                engine::container_action(s(p, "id"), action, log).await?;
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
            let mut locks = load_container_locks().await.unwrap_or_default();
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
            let project_list = projects::list_projects(&current_containers).await.unwrap_or_default();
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
                log(&format!("이미지 정리 오류: {e}\n"));
            } else {
                log("미사용 이미지 정리 완료.\n");
            }

            // 6. 볼륨 정리 (요청된 경우)
            if p["volumes"] == true {
                if let Err(e) = cli(&args(["volume", "prune", "-f"]), long()).await {
                    log(&format!("볼륨 정리 오류: {e}\n"));
                } else {
                    log("미사용 볼륨 정리 완료.\n");
                }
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
                return Ok(());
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
            let dir = data().join("snapshots");
            tokio::fs::remove_file(dir.join(format!("{}.tar", s(p, "id")))).await?;
            tokio::fs::remove_file(dir.join(format!("{}.json", s(p, "id")))).await?;
        }
        "restoreSnapshot" => restore_snapshot(s(p, "id"), log).await?,
        _ => bail!("Unknown job"),
    }
    Ok(())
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

    let host = &inspect["HostConfig"];
    let config = &inspect["Config"];
    let mut unsupported = vec![];
    for (key, label) in [
        ("Privileged", "privileged"),
        ("ReadonlyRootfs", "읽기 전용 루트 파일시스템"),
        ("AutoRemove", "자동 삭제"),
    ] {
        if host[key] == true {
            unsupported.push(label);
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
    ] {
        if host[key].as_array().is_some_and(|items| !items.is_empty()) {
            unsupported.push(label);
        }
    }
    if host["Tmpfs"]
        .as_object()
        .is_some_and(|items| !items.is_empty())
    {
        unsupported.push("tmpfs");
    }
    if config["Tty"] == true || config["OpenStdin"] == true {
        unsupported.push("대화형 입출력");
    }
    if inspect["NetworkSettings"]["Networks"]
        .as_object()
        .is_some_and(|networks| networks.len() > 1)
    {
        unsupported.push("다중 네트워크 연결");
    }
    if !unsupported.is_empty() {
        bail!(
            "이 컨테이너는 편집 화면에서 보존할 수 없는 고급 설정을 사용합니다: {}. Compose 파일이나 Docker CLI에서 변경해 주세요.",
            unsupported.join(", ")
        );
    }

    let original_name = inspect["Name"]
        .as_str()
        .unwrap_or_default()
        .trim_start_matches('/');
    if original_name.is_empty() {
        bail!("기존 컨테이너 이름을 확인할 수 없습니다.");
    }
    let requested_name = p["name"]
        .as_str()
        .filter(|name| !name.is_empty())
        .unwrap_or(original_name);
    let backup_name = format!(
        "{original_name}.naru-backup-{}",
        job_id.chars().take(8).collect::<String>()
    );
    let was_running = inspect["State"]["Running"].as_bool().unwrap_or(false);
    let was_paused = inspect["State"]["Paused"].as_bool().unwrap_or(false);

    if was_paused {
        cli(&args(["unpause", s(p, "id")]), Opts::timeout(60).log(log)).await?;
    }
    if was_running {
        log("기존 컨테이너를 중지합니다.\n");
        cli(
            &args(["stop", "--time", "10", s(p, "id")]),
            Opts::timeout(60).log(log),
        )
        .await?;
    }
    cli(
        &args(["rename", s(p, "id"), &backup_name]),
        Opts::timeout(60).log(log),
    )
    .await?;
    log(&format!("기존 컨테이너 임시 보관: {backup_name}\n"));

    let mut create_input = p.clone();
    create_input["name"] = requested_name.into();
    let mut create_args = container_create_args(&create_input).await?;
    if let Some(workdir) = inspect["Config"]["WorkingDir"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        create_args.splice(1..1, ["--workdir".into(), workdir.into()]);
    }
    if let Some(user) = inspect["Config"]["User"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        create_args.splice(1..1, ["--user".into(), user.into()]);
    }
    if let Some(entrypoint) = inspect["Config"]["Entrypoint"]
        .as_array()
        .and_then(|value| value.first())
        .and_then(Value::as_str)
    {
        create_args.splice(1..1, ["--entrypoint".into(), entrypoint.into()]);
    }
    if let Some(hostname) = inspect["Config"]["Hostname"]
        .as_str()
        .filter(|value| !value.is_empty())
    {
        create_args.splice(1..1, ["--hostname".into(), hostname.into()]);
    }
    if let Some(network) = inspect["HostConfig"]["NetworkMode"]
        .as_str()
        .filter(|value| !value.is_empty() && *value != "default")
    {
        create_args.splice(1..1, ["--network".into(), network.into()]);
    }
    if let Some(labels) = labels {
        for (key, value) in labels {
            if let Some(value) = value.as_str() {
                create_args.splice(1..1, ["--label".into(), format!("{key}={value}")]);
            }
        }
    }

    let apply = async {
        cli(&create_args, Opts::timeout(15 * 60).log(log)).await?;
        // A stopped container is started too when the change was made to get it running.
        if was_running || p["start"] == true {
            cli(&args(["start", requested_name]), Opts::timeout(60).log(log)).await?;
            if was_paused {
                cli(&args(["pause", requested_name]), Opts::timeout(60).log(log)).await?;
            }
        }
        anyhow::Ok(())
    }
    .await;
    if let Err(error) = apply {
        log("새 설정 적용 실패, 기존 컨테이너를 복구합니다.\n");
        let _ = cli(
            &args(["rm", "-f", requested_name]),
            Opts::timeout(60).log(log),
        )
        .await;
        cli(
            &args(["rename", &backup_name, original_name]),
            Opts::timeout(60).log(log),
        )
        .await?;
        if was_running {
            cli(&args(["start", original_name]), Opts::timeout(60).log(log)).await?;
            if was_paused {
                cli(&args(["pause", original_name]), Opts::timeout(60).log(log)).await?;
            }
        }
        bail!("설정 적용에 실패하여 기존 컨테이너를 복구했습니다: {error}");
    }
    cli(&args(["rm", &backup_name]), Opts::timeout(60).log(log)).await?;
    log("컨테이너 설정 변경 완료.\n");
    Ok(())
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
        if !tar.exists() {
            download(TRIVY_URL, &tar, Some(log)).await?;
        }
        if sha256(&tar).await? != TRIVY_SHA256 {
            bail!("Trivy SHA256 검증 실패.");
        }
        let linux = wslpath(&tar.to_string_lossy()).await?;
        wsl(
            &args(["tar", "-xzf", &linux, "-C", "/usr/local/bin", "trivy"]),
            Opts::default(),
        )
        .await?;
    }
    let input = format!("/var/lib/naru/scan-{id}.tar");
    cli(
        &args(["save", "-o", &input, image]),
        Opts::timeout(15 * 60).log(log),
    )
    .await?;
    let result = async {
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
    wsl(&args(["rm", "-f", &input]), Opts::default()).await?;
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
    runtime::stop(log).await?;
    let stamp = chrono::Utc::now().timestamp_millis();
    let backup = dir.join(format!("pre-restore-{stamp}.tar"));
    let location = data().join("wsl").to_string_lossy().into_owned();
    command(
        "wsl.exe",
        &args(["--export", DISTRO, &backup.to_string_lossy()]),
        Opts::timeout(15 * 60).log(log),
    )
    .await?;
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
        command(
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
        .await?;
        return Err(e);
    }
    log(&format!(
        "스냅샷 복원 완료. 변경 전 백업: {}\n",
        backup.display()
    ));
    Ok(())
}
