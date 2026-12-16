//! Compose projects: grouped from container labels, Naru-saved compose files and earlier sightings,
//! so a project stays listed after `down` and can be brought up again.
use crate::connections::{endpoint_key, remote_command};
use crate::context::{engine_key, remote_target, target};
use crate::engine;
use crate::jobs::PROJECT_NAME;
use crate::runner::{args, command, Log, Opts};
use crate::state::{atomic_json, data, read_json};
use crate::tools::ensure_windows_tool;
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

// Compose labels every container it creates; these let Naru group and manage existing projects.
pub const LABEL_PROJECT: &str = "com.docker.compose.project";
pub const LABEL_WORKING_DIR: &str = "com.docker.compose.project.working_dir";
pub const LABEL_CONFIG_FILES: &str = "com.docker.compose.project.config_files";
pub const LABEL_ENV_FILES: &str = "com.docker.compose.project.environment_file";
pub const LABEL_SERVICE: &str = "com.docker.compose.service";
pub const HOST: &str = "npipe:////./pipe/naru_engine";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Known {
    pub working_dir: String,
    pub config_files: Vec<String>,
    pub env_files: Vec<String>,
    pub managed: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub name: String,
    #[serde(flatten)]
    pub known: Known,
    pub files_found: bool,
}

pub struct Scope {
    pub registry: PathBuf,
    pub managed_dir: PathBuf,
}

pub fn scope() -> Scope {
    let base = if remote_target() {
        data().join("engines").join(engine_key())
    } else {
        data().to_path_buf()
    };
    Scope {
        registry: base.join("projects.json"),
        managed_dir: base.join("compose"),
    }
}

fn split(value: Option<&str>) -> Vec<String> {
    value
        .map(|v| {
            v.split(',')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

pub fn label<'a>(container: &'a Value, key: &str) -> Option<&'a str> {
    container["Labels"][key].as_str()
}

/// The labels naming the files Naru hands to Compose.
const PATH_LABELS: [&str; 3] = [LABEL_WORKING_DIR, LABEL_CONFIG_FILES, LABEL_ENV_FILES];
/// The labels identifying which Compose project and service a container belongs to.
const IDENTITY_LABELS: [&str; 2] = [LABEL_PROJECT, LABEL_SERVICE];

/// Whether a container's Compose path labels were set when it was created (by Compose or the user)
/// rather than inherited from its image: an image's LABELs are copied to every container run from it,
/// so an image author could otherwise choose the files Naru runs Compose with. Compose always writes
/// its own values, which replace the image's.
fn labels_set_at_create(container: &Value, images: &Value) -> bool {
    let image_id = container["ImageID"].as_str().unwrap_or_default();
    let Some(image) = images.as_array().into_iter().flatten().find(|i| !image_id.is_empty() && i["Id"].as_str() == Some(image_id)) else {
        // Without the image, where the labels came from cannot be told.
        return false;
    };
    PATH_LABELS.iter().all(|key| match (label(container, key), image["Labels"][*key].as_str()) {
        (Some(value), Some(inherited)) => value != inherited,
        _ => true,
    })
}

/// Whether `com.docker.compose.project` and `com.docker.compose.service` on an inspected container
/// were set at container creation time rather than inherited from its image's LABELs.
pub fn compose_identity_set_at_create(inspect: &Value, images: &Value) -> bool {
    let image_id = inspect["Image"].as_str().unwrap_or_default();
    let Some(image) = images.as_array().into_iter().flatten().find(|i| !image_id.is_empty() && i["Id"].as_str() == Some(image_id)) else {
        return false;
    };
    let container_labels = inspect["Config"]["Labels"].as_object();
    IDENTITY_LABELS.iter().all(|key| {
        let c_val = container_labels.and_then(|m| m.get(*key)).and_then(Value::as_str);
        let i_val = image["Labels"][*key].as_str();
        match (c_val, i_val) {
            (Some(value), Some(inherited)) => value != inherited,
            _ => true,
        }
    })
}

/// A path Naru may give Compose or check for existence. For the local engine: an absolute local Windows
/// path (a drive path, or a rooted POSIX path), never a UNC or device path, which would make Naru open
/// a network share. For a remote engine: an absolute POSIX path.
pub fn trusted_path(path: &str, remote: bool) -> bool {
    if path.is_empty() || path.len() > 4096 || path.contains(['\0', '\r', '\n']) || path.split(['/', '\\']).any(|p| p == "..") {
        return false;
    }
    if remote {
        return path.starts_with('/');
    }
    let b = path.as_bytes();
    let drive = b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/') && !path[2..].contains(':');
    let rooted = b[0] == b'/' && !matches!(b.get(1), Some(b'/' | b'\\')) && !path.contains(':');
    drive || rooted
}

fn trusted_known(k: &Known, remote: bool) -> bool {
    trusted_path(&k.working_dir, remote) && k.config_files.iter().chain(&k.env_files).all(|f| trusted_path(f, remote))
}

pub async fn list_projects(containers: &Value) -> Result<Vec<Project>> {
    let Scope {
        registry,
        managed_dir,
    } = scope();
    let mut known: BTreeMap<String, Known> = read_json(&registry, Some(BTreeMap::new())).await?;
    let before = known.clone();
    tokio::fs::create_dir_all(&managed_dir).await?;
    let mut entries = tokio::fs::read_dir(&managed_dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().await?.is_dir() && PROJECT_NAME.is_match(&name) {
            let folder = managed_dir.join(&name);
            known.insert(
                name,
                Known {
                    working_dir: folder.to_string_lossy().into_owned(),
                    config_files: vec![folder.join("compose.yaml").to_string_lossy().into_owned()],
                    env_files: vec![],
                    managed: true,
                },
            );
        }
    }
    let remote = remote_target();
    let mut sightings = vec![];
    for c in containers.as_array().into_iter().flatten() {
        let Some(name) = label(c, LABEL_PROJECT) else {
            continue;
        };
        if known.get(name).is_some_and(|k| k.managed) {
            continue;
        }
        let Some(working_dir) = label(c, LABEL_WORKING_DIR) else {
            continue;
        };
        let seen = Known {
            working_dir: working_dir.to_string(),
            config_files: split(label(c, LABEL_CONFIG_FILES)),
            env_files: split(label(c, LABEL_ENV_FILES)),
            managed: false,
        };
        if known.get(name) != Some(&seen) && trusted_known(&seen, remote) {
            sightings.push((name.to_string(), seen, c));
        }
    }
    // Only new or changed sightings need the image list, so steady polls cost nothing extra.
    if !sightings.is_empty() {
        if let Ok(images) = engine::list("images").await {
            for (name, seen, c) in sightings {
                if labels_set_at_create(c, &images) {
                    known.insert(name, seen);
                }
            }
        }
    }
    if known != before {
        // Apply only what this listing added to the file as it is now, so a record removed meanwhile stays removed.
        let _guard = REGISTRY_LOCK.lock().await;
        let mut current: BTreeMap<String, Known> = read_json(&registry, Some(BTreeMap::new())).await?;
        for (name, k) in &known {
            if before.get(name) != Some(k) {
                current.insert(name.clone(), k.clone());
            }
        }
        known = current;
        atomic_json(&registry, &known).await?;
    }
    // Records saved before paths were checked stay listed, but their files are never opened.
    let usable = |k: &Known| k.managed || trusted_known(k, remote);
    let remote_files: Vec<String> = if remote {
        known.values().filter(|k| !k.managed && usable(k)).flat_map(|k| k.config_files.clone()).collect()
    } else {
        vec![]
    };
    let on_remote = remote_files_exist(remote_files).await;
    let mut projects = vec![];
    for (name, k) in known {
        let mut found = !k.config_files.is_empty() && usable(&k);
        if found {
            for file in &k.config_files {
                let exists = if remote && !k.managed {
                    on_remote.get(file).copied().unwrap_or(false)
                } else {
                    Path::new(file).exists()
                };
                found &= exists;
            }
        }
        projects.push(Project {
            name,
            known: k,
            files_found: found,
        });
    }
    Ok(projects)
}

pub async fn find_project(name: &str, containers: &Value) -> Result<Project> {
    list_projects(containers)
        .await?
        .into_iter()
        .find(|p| p.name == name)
        .ok_or_else(|| anyhow!("프로젝트를 찾을 수 없습니다."))
}

pub fn members(containers: &Value, name: &str) -> Vec<Value> {
    containers
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| label(c, LABEL_PROJECT) == Some(name))
        .cloned()
        .collect()
}

/// Serializes read-modify-write of the project registry: concurrent removals would otherwise
/// each write back the others' records, so only one of several selected projects was removed.
static REGISTRY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn drop_record(name: &str) -> Result<()> {
    let Scope {
        registry,
        managed_dir,
    } = scope();
    drop_record_at(&registry, &managed_dir, name).await
}

async fn drop_record_at(registry: &Path, managed_dir: &Path, name: &str) -> Result<()> {
    let _guard = REGISTRY_LOCK.lock().await;
    let mut known: BTreeMap<String, Known> = read_json(&registry, Some(BTreeMap::new())).await?;
    if known.get(name).is_some_and(|k| k.managed) {
        // A folder left behind is listed again as a project, so a failed removal is reported.
        match tokio::fs::remove_dir_all(managed_dir.join(name)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                bail!("프로젝트 폴더를 삭제하지 못했습니다: {e}");
            }
            _ => {}
        }
    }
    known.remove(name);
    atomic_json(&registry, &known).await
}

pub async fn forget_project(name: &str, containers: &Value) -> Result<()> {
    if !members(containers, name).is_empty() {
        bail!("컨테이너가 남아 있는 프로젝트는 목록에서 제거할 수 없습니다.");
    }
    drop_record(name).await
}

pub async fn delete_project(name: &str, log: &Log) -> Result<()> {
    let mut containers = engine::list("containers").await?;
    let project = list_projects(&containers)
        .await?
        .into_iter()
        .find(|p| p.name == name);
    let mut list = members(&containers, name);
    if !list.is_empty() {
        log(&format!("소속 컨테이너 {}개를 정리합니다.\n", list.len()));
        if let Some(project) = project.as_ref().filter(|p| p.files_found) {
            log("docker compose down 실행 중...\n");
            if let Err(e) = compose(project, &args(["down"]), log).await {
                log(&format!(
                    "compose down 실패, 개별 컨테이너를 직접 삭제합니다: {e}\n"
                ));
            }
            containers = engine::list("containers").await?;
            list = members(&containers, name);
        }
        for c in list {
            let id = c["Id"].as_str().unwrap_or_default();
            let label = c["Names"][0].as_str().unwrap_or(id).to_string();
            let running = c["State"] == "running"
                || c["Status"].as_str().is_some_and(|s| s.starts_with("Up"));
            if running {
                log(&format!("컨테이너 정지: {label}\n"));
                let _ = engine::container_action(id, "stop", log).await;
            }
            log(&format!("컨테이너 삭제: {label}\n"));
            if let Err(e) = engine::container_action(id, "remove", log).await {
                log(&format!("컨테이너 삭제 오류 ({id}): {e}\n"));
            }
        }
    }
    let remaining = members(&engine::list("containers").await?, name).len();
    if remaining > 0 {
        bail!("컨테이너 삭제에 실패하여 프로젝트를 삭제할 수 없습니다. (남은 컨테이너: {remaining}개)");
    }
    drop_record(name).await?;
    log(&format!("프로젝트 '{name}' 삭제 완료.\n"));
    Ok(())
}

/// How long a remote compose file check is trusted; the project list polls far more often than files move.
const FILE_CHECK_TTL: Duration = Duration::from_secs(120);
/// A failed check is tried again sooner, but still not on every poll.
const FILE_CHECK_RETRY: Duration = Duration::from_secs(30);

/// A remote file check: checked at, exists, trusted for.
type FileCheck = (Instant, bool, Duration);
/// Remote file checks per endpoint and path.
static FILE_CHECKS: LazyLock<Mutex<HashMap<String, FileCheck>>> = LazyLock::new(Default::default);

/// Whether compose files exist on the remote host. All unknown paths are checked with one SSH login,
/// and answers are kept for FILE_CHECK_TTL, so the polled project list does not log in on every poll.
async fn remote_files_exist(files: Vec<String>) -> HashMap<String, bool> {
    let endpoint = endpoint_key(&target());
    let key = |file: &str| format!("{endpoint}
{file}");
    let mut known = HashMap::new();
    let mut unknown: Vec<String> = vec![];
    {
        let checks = FILE_CHECKS.lock().unwrap();
        for file in files {
            match checks.get(&key(&file)) {
                Some((at, exists, ttl)) if at.elapsed() < *ttl => {
                    known.insert(file, *exists);
                }
                _ if !unknown.contains(&file) => unknown.push(file),
                _ => {}
            }
        }
    }
    if unknown.is_empty() {
        return known;
    }
    let mut cmd = args(["sh", "-c", r#"for f in "$@"; do if test -f "$f"; then echo 1; else echo 0; fi; done"#, "sh"]);
    cmd.extend(unknown.iter().cloned());
    let answers = remote_command(&cmd, Opts::timeout(20))
        .await
        .ok()
        .map(|out| out.lines().map(|l| l.trim() == "1").collect::<Vec<_>>())
        .filter(|lines| lines.len() == unknown.len());
    let now = Instant::now();
    let mut checks = FILE_CHECKS.lock().unwrap();
    checks.retain(|_, (at, _, ttl)| at.elapsed() < *ttl);
    for (i, file) in unknown.into_iter().enumerate() {
        let (exists, ttl) = match &answers {
            Some(lines) => (lines[i], FILE_CHECK_TTL),
            None => (false, FILE_CHECK_RETRY),
        };
        checks.insert(key(&file), (now, exists, ttl));
        known.insert(file, exists);
    }
    known
}

/// Compose files Naru did not save itself are opened only at checked paths.
fn require_trusted(project: &Project) -> Result<()> {
    if !project.known.managed && !trusted_known(&project.known, remote_target()) {
        bail!("프로젝트의 Compose 파일 경로를 사용할 수 없습니다. 원격 공유나 장치 경로는 지원하지 않습니다.");
    }
    Ok(())
}

pub async fn read_project_files(project: &Project) -> Result<Value> {
    require_trusted(project)?;
    let mut out = vec![];
    for file in &project.known.config_files {
        if remote_target() && !project.known.managed {
            let text = remote_command(
                &args(["head", "-c", "1048576", "--", file]),
                Opts::default(),
            )
            .await
            .ok();
            out.push(json!({ "path": file, "text": text }));
            continue;
        }
        match tokio::fs::metadata(file).await {
            Ok(m) if m.is_file() && m.len() > 1024 * 1024 => {
                out.push(json!({ "path": file, "text": null, "error": "파일이 너무 큽니다." }))
            }
            Ok(m) if m.is_file() => {
                out.push(json!({ "path": file, "text": tokio::fs::read_to_string(file).await? }))
            }
            _ => out.push(json!({ "path": file, "text": null })),
        }
    }
    Ok(out.into())
}

pub async fn save_managed_project(name: &str, yaml: &str) -> Result<()> {
    let folder = scope().managed_dir.join(name);
    tokio::fs::create_dir_all(&folder).await?;
    tokio::fs::write(folder.join("compose.yaml"), yaml).await?;
    Ok(())
}

fn yaml_key(value: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(value.to_string())
}

fn set_service_value(service: &mut serde_yaml::Mapping, key: &str, value: serde_yaml::Value) {
    service.insert(yaml_key(key), value);
}

fn remove_service_value(service: &mut serde_yaml::Mapping, key: &str) {
    service.remove(yaml_key(key));
}

async fn read_compose_file(project: &Project, file: &str) -> Result<String> {
    if remote_target() && !project.known.managed {
        return remote_command(
            &args(["head", "-c", "1048576", "--", file]),
            Opts::default(),
        )
        .await;
    }
    Ok(tokio::fs::read_to_string(file).await?)
}

async fn write_compose_file(project: &Project, file: &str, text: &str) -> Result<()> {
    if remote_target() && !project.known.managed {
        remote_command(&args(["tee", "--", file]), Opts::default().input(text)).await?;
    } else {
        tokio::fs::write(file, text).await?;
    }
    Ok(())
}

fn apply_service_input(
    document: &mut serde_yaml::Value,
    service_name: &str,
    input: &Value,
) -> Result<()> {
    let service = document
        .get_mut("services")
        .and_then(serde_yaml::Value::as_mapping_mut)
        .and_then(|services| services.get_mut(yaml_key(service_name)))
        .and_then(serde_yaml::Value::as_mapping_mut)
        .ok_or_else(|| anyhow!("Compose 서비스 정의를 수정할 수 없습니다."))?;

    set_service_value(
        service,
        "image",
        yaml_key(input["image"].as_str().unwrap_or_default()),
    );
    if let Some(name) = input["name"].as_str().filter(|name| !name.is_empty()) {
        set_service_value(service, "container_name", yaml_key(name));
    } else {
        remove_service_value(service, "container_name");
    }
    set_service_value(
        service,
        "environment",
        serde_yaml::to_value(input["env"].as_array().cloned().unwrap_or_default())?,
    );
    let ports = input["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|port| {
            format!(
                "{}:{}:{}/{}",
                port["hostIp"].as_str().unwrap_or("127.0.0.1"),
                port["host"].as_i64().unwrap_or_default(),
                port["container"].as_i64().unwrap_or_default(),
                port["protocol"].as_str().unwrap_or("tcp")
            )
        })
        .collect::<Vec<_>>();
    set_service_value(service, "ports", serde_yaml::to_value(ports)?);
    let volumes = input["mounts"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|mount| {
            format!(
                "{}:{}{}",
                mount["source"].as_str().unwrap_or_default(),
                mount["target"].as_str().unwrap_or_default(),
                if mount["readOnly"] == true { ":ro" } else { "" }
            )
        })
        .collect::<Vec<_>>();
    set_service_value(service, "volumes", serde_yaml::to_value(volumes)?);
    if input["command"]
        .as_array()
        .is_some_and(|command| !command.is_empty())
    {
        set_service_value(
            service,
            "command",
            serde_yaml::to_value(input["command"].clone())?,
        );
    } else {
        remove_service_value(service, "command");
    }
    match input["restart"].as_str() {
        Some("no") | None => remove_service_value(service, "restart"),
        Some(restart) => set_service_value(service, "restart", yaml_key(restart)),
    }
    match input["nanoCpus"].as_i64() {
        Some(value) if value > 0 => set_service_value(
            service,
            "cpus",
            yaml_key(&format!("{}", value as f64 / 1_000_000_000.0)),
        ),
        _ => remove_service_value(service, "cpus"),
    }
    match input["memory"].as_i64() {
        Some(value) if value > 0 => {
            set_service_value(service, "mem_limit", yaml_key(&format!("{value}b")))
        }
        _ => remove_service_value(service, "mem_limit"),
    }
    Ok(())
}

/// Updates the source Compose service and recreates only that service. The original file is
/// restored and applied again if Compose rejects the new definition.
pub async fn update_service(
    project: &Project,
    service_name: &str,
    input: &Value,
    log: &Log,
) -> Result<()> {
    require_trusted(project)?;
    let mut selected = None;
    for file in project.known.config_files.iter().rev() {
        let source = read_compose_file(project, file).await?;
        let document: serde_yaml::Value = serde_yaml::from_str(&source)?;
        let exists = document
            .get("services")
            .and_then(serde_yaml::Value::as_mapping)
            .is_some_and(|services| services.contains_key(yaml_key(service_name)));
        if exists {
            selected = Some((file.clone(), source, document));
            break;
        }
    }
    let Some((file, original, mut document)) = selected else {
        bail!("Compose 서비스 정의를 찾을 수 없습니다: {service_name}");
    };
    apply_service_input(&mut document, service_name, input)?;

    let changed = serde_yaml::to_string(&document)?;
    write_compose_file(project, &file, &changed).await?;
    log(&format!("Compose 서비스 설정 저장: {file}\n"));
    let apply = compose(
        project,
        &args([
            "up",
            "--detach",
            "--force-recreate",
            "--no-deps",
            service_name,
        ]),
        log,
    )
    .await;
    if let Err(error) = apply {
        log("Compose 적용 실패, 원본 파일과 서비스를 복구합니다.\n");
        write_compose_file(project, &file, &original).await?;
        let restore = compose(
            project,
            &args([
                "up",
                "--detach",
                "--force-recreate",
                "--no-deps",
                service_name,
            ]),
            log,
        )
        .await;
        if let Err(restore_error) = restore {
            bail!("설정 적용 실패: {error}. 원본 파일은 복구했지만 서비스 복구도 실패했습니다: {restore_error}");
        }
        bail!("설정 적용에 실패하여 원본 Compose 설정과 서비스를 복구했습니다: {error}");
    }
    Ok(())
}

fn compose_args(
    project: &Project,
    working_dir: &str,
    files: &[String],
    extra: &[String],
) -> Vec<String> {
    let mut a = args([
        "--project-name",
        &project.name,
        "--project-directory",
        working_dir,
    ]);
    for file in files {
        a.extend(["--file".into(), file.clone()]);
    }
    for file in &project.known.env_files {
        a.extend(["--env-file".into(), file.clone()]);
    }
    a.extend_from_slice(extra);
    a
}

/// Runs Windows Compose against Naru's pipe; the pipe maps Windows bind paths for the engine.
pub async fn compose(project: &Project, extra: &[String], log: &Log) -> Result<String> {
    require_trusted(project)?;
    let opts = Opts::timeout(30 * 60).log(log);
    if remote_target() {
        let working_dir = if project.known.managed {
            format!("/var/tmp/naru-compose/{}/{}", engine_key(), project.name)
        } else {
            project.known.working_dir.clone()
        };
        if !working_dir.starts_with('/') {
            bail!("원격 Compose 작업 경로를 확인해 주세요.");
        }
        let mut opts = opts;
        let files = if project.known.managed {
            remote_command(&args(["mkdir", "-p", "--", &working_dir]), Opts::default()).await?;
            opts.input = Some(tokio::fs::read(&project.known.config_files[0]).await?);
            vec!["-".to_string()]
        } else {
            project.known.config_files.clone()
        };
        let mut all = args(["docker", "compose"]);
        all.extend(compose_args(project, &working_dir, &files, extra));
        return remote_command(&all, opts).await;
    }
    crate::bridge::verify_naru_pipe_owner()?;
    let binary = ensure_windows_tool("compose", log).await?;
    let mut opts = opts;
    opts.cwd = Some(PathBuf::from(&project.known.working_dir));
    opts.env = vec![
        ("DOCKER_HOST".into(), HOST.into()),
        ("DOCKER_CONTEXT".into(), String::new()),
        ("COMPOSE_PROGRESS".into(), "plain".into()),
    ];
    command(
        &binary.to_string_lossy(),
        &compose_args(
            project,
            &project.known.working_dir,
            &project.known.config_files,
            extra,
        ),
        opts,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_project_removals_all_take_effect() {
        let dir = std::env::temp_dir().join(format!("naru-registry-{}", uuid::Uuid::new_v4()));
        let registry = dir.join("projects.json");
        let managed_dir = dir.join("compose");
        let names: Vec<String> = (0..8).map(|i| format!("empty-{i}")).collect();
        let mut known: BTreeMap<String, Known> = names
            .iter()
            .map(|n| (n.clone(), Known { working_dir: "C:\\app".into(), config_files: vec![], env_files: vec![], managed: false }))
            .collect();
        known.insert("keep".into(), Known { working_dir: "C:\\keep".into(), config_files: vec![], env_files: vec![], managed: false });
        atomic_json(&registry, &known).await.unwrap();
        let removals = names.iter().map(|n| drop_record_at(&registry, &managed_dir, n));
        for result in futures_util::future::join_all(removals).await {
            result.unwrap();
        }
        let left: BTreeMap<String, Known> = read_json(&registry, None).await.unwrap();
        assert_eq!(left.keys().collect::<Vec<_>>(), vec!["keep"], "every selected project is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_paths_must_be_local_or_remote_absolute() {
        for ok in ["C:\\work\\app", "d:/work/app/compose.yaml", "/home/me/app"] {
            assert!(trusted_path(ok, false), "{ok}");
        }
        for bad in [
            "\\\\127.0.0.1\\C$\\poc\\compose.yaml",
            "//server/share/compose.yaml",
            "\\\\?\\GLOBALROOT\\x",
            "\\\\.\\pipe\\x",
            "/\\server\\share",
            "\\poc\\compose.yaml",
            "poc\\compose.yaml",
            "C:poc",
            "C:\\poc\\compose.yaml:stream",
            "C:\\poc\\..\\..\\x",
            "",
        ] {
            assert!(!trusted_path(bad, false), "{bad}");
        }
        assert!(trusted_path("/srv/app/compose.yaml", true));
        assert!(!trusted_path("C:\\app", true));
        assert!(!trusted_path("/srv/../etc", true));
    }

    #[test]
    fn compose_labels_inherited_from_the_image_are_not_trusted() {
        let images = json!([
            { "Id": "sha256:evil", "Labels": { LABEL_WORKING_DIR: "C:\\poc", LABEL_CONFIG_FILES: "C:\\poc\\compose.yaml" } },
            { "Id": "sha256:plain", "Labels": null },
        ]);
        let container = |image: &str, dir: &str| json!({ "ImageID": image, "Labels": { LABEL_PROJECT: "p", LABEL_WORKING_DIR: dir, LABEL_CONFIG_FILES: format!("{dir}\\compose.yaml") } });
        assert!(!labels_set_at_create(&container("sha256:evil", "C:\\poc"), &images));
        // Compose replaced the image's values with its own.
        assert!(labels_set_at_create(&container("sha256:evil", "C:\\work"), &images));
        assert!(labels_set_at_create(&container("sha256:plain", "C:\\work"), &images));
        assert!(!labels_set_at_create(&container("sha256:gone", "C:\\work"), &images));
    }

    #[test]
    fn compose_service_settings_are_replaced_without_touching_other_services() {
        let mut document: serde_yaml::Value = serde_yaml::from_str(
            r#"
services:
  web:
    image: old
    restart: always
  db:
    image: postgres
"#,
        )
        .unwrap();
        let input = json!({
            "image": "nginx:alpine",
            "name": "web-app",
            "env": ["MODE=prod"],
            "ports": [{"host": 8080, "container": 80, "protocol": "tcp"}],
            "mounts": [{"source": "web-data", "target": "/data", "readOnly": true}],
            "command": ["nginx", "-g", "daemon off;"],
            "restart": "unless-stopped",
            "nanoCpus": 1_500_000_000_i64,
            "memory": 536_870_912_i64
        });

        apply_service_input(&mut document, "web", &input).unwrap();

        let web = &document["services"]["web"];
        assert_eq!(web["image"].as_str(), Some("nginx:alpine"));
        assert_eq!(web["container_name"].as_str(), Some("web-app"));
        assert_eq!(web["ports"][0].as_str(), Some("127.0.0.1:8080:80/tcp"));
        assert_eq!(web["volumes"][0].as_str(), Some("web-data:/data:ro"));
        assert_eq!(web["cpus"].as_str(), Some("1.5"));
        assert_eq!(web["mem_limit"].as_str(), Some("536870912b"));
        assert_eq!(
            document["services"]["db"]["image"].as_str(),
            Some("postgres")
        );
    }

    #[test]
    fn compose_identity_rejects_image_inherited_labels() {
        let images = json!([{
            "Id": "sha256:abc",
            "Labels": {
                "com.docker.compose.project": "victim",
                "com.docker.compose.service": "web"
            }
        }]);
        let inherited = json!({
            "Image": "sha256:abc",
            "Config": {
                "Labels": {
                    "com.docker.compose.project": "victim",
                    "com.docker.compose.service": "web"
                }
            }
        });
        assert!(!compose_identity_set_at_create(&inherited, &images));

        let real_compose = json!({
            "Image": "sha256:abc",
            "Config": {
                "Labels": {
                    "com.docker.compose.project": "real-proj",
                    "com.docker.compose.service": "api"
                }
            }
        });
        assert!(compose_identity_set_at_create(&real_compose, &images));
    }
}
