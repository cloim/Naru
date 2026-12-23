//! First-run setup the screens walk through: WSL readiness, where data lives and Windows integration.
//! Everything is stored in app.json and settings.json; nothing depends on environment files.
use crate::runner::{args, command, powershell, run, Opts};
use crate::state::{app_config, app_file, app_port, atomic_json, data, default_data, AppConfig, DEFAULT_PORT, DISTRO};
use crate::web::{invalid, ok, ApiResult};
use anyhow::{anyhow, Result};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Set by the desktop shell: how to restart the app, and that a packaged executable exists for login start.
pub struct Shell {
    pub restart: Box<dyn Fn() + Send + Sync>,
    pub quit: Box<dyn Fn() + Send + Sync>,
    pub executable: PathBuf,
}

/// The runtime image, its packages and the Windows tools all download during setup.
const MIN_FREE: u64 = 10 * 1024 * 1024 * 1024;

static SHELL: OnceLock<Shell> = OnceLock::new();

pub fn attach_shell(shell: Shell) {
    let _ = SHELL.set(shell);
}

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

async fn wsl_state() -> Value {
    // `wsl --version` only succeeds with the Store WSL installed; older inbox WSL prints usage instead.
    match run("wsl.exe", &args(["--version"]), Opts::timeout(20)).await {
        Ok(out) if out.code == Some(0) => {
            let version = out.stdout.lines().next().and_then(|l| l.split(':').nth(1)).map(|v| v.trim().to_string());
            json!({ "installed": true, "version": version })
        }
        Ok(out) => json!({ "installed": false, "detail": if out.stdout.is_empty() { out.stderr } else { out.stdout } }),
        Err(e) => json!({ "installed": false, "detail": e.to_string() }),
    }
}

/// The hypervisor under Windows, read from CPUID: its vendor and whether Windows is its root partition.
/// WSL 2 needs the Windows hypervisor running as root; any other vendor means Windows itself is a guest
/// (VirtualBox, VMware and the like), which `HypervisorPresent` cannot tell apart.
fn hypervisor() -> (Option<String>, bool) {
    #[cfg(target_arch = "x86_64")]
    #[allow(unused_unsafe)]
    unsafe {
        use std::arch::x86_64::__cpuid;
        if __cpuid(1).ecx & (1 << 31) == 0 {
            return (None, false);
        }
        let leaf = __cpuid(0x4000_0000);
        let bytes: Vec<u8> = [leaf.ebx, leaf.ecx, leaf.edx].iter().flat_map(|r| r.to_le_bytes()).collect();
        let vendor = String::from_utf8_lossy(&bytes).trim_end_matches('\0').trim().to_string();
        // HV_PARTITION_PRIVILEGE_MASK bit 0 (CreatePartitions) is granted only to the root partition.
        let root = vendor == "Microsoft Hv" && leaf.eax >= 0x4000_0003 && __cpuid(0x4000_0003).ebx & 1 == 1;
        (Some(vendor), root)
    }
    #[cfg(not(target_arch = "x86_64"))]
    (None, false)
}

fn vm_name(vendor: &str) -> String {
    match vendor {
        "VBoxVBoxVBox" => "VirtualBox",
        "VMwareVMware" => "VMware",
        "Microsoft Hv" => "Hyper-V",
        "KVMKVMKVM" => "KVM",
        "TCGTCGTCGTCG" => "QEMU",
        "prl hyperv" => "Parallels",
        "XenVMMXenVMM" => "Xen",
        other => other,
    }
    .to_string()
}

/// A feature change (the Virtual Machine Platform, say) waits for the next restart.
async fn reboot_pending() -> bool {
    let key = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending";
    run("reg.exe", &args(["query", key]), Opts::timeout(10)).await.is_ok_and(|o| o.code == Some(0))
}

/// `state` is ready, restart (a pending restart turns the hypervisor on), platform (the CPU can do it but the
/// Windows hypervisor is off) or firmware (virtualization is off in the BIOS or the VM settings).
async fn virtualization() -> Value {
    let (vendor, root) = hypervisor();
    let vm = vendor.as_deref().filter(|_| !root).map(vm_name);
    if root {
        return json!({ "ready": true, "state": "ready", "vm": Value::Null });
    }
    if reboot_pending().await {
        return json!({ "ready": false, "state": "restart", "vm": vm });
    }
    // Without the Windows hypervisor the processor flags are visible and tell whether it could start.
    let out = powershell("naru-virtualization.ps1", Opts::timeout(30)).await;
    let v: Value = out.ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let capable = v["firmware"] == true && v["slat"] == true;
    let state = if capable || v.is_null() { "platform" } else { "firmware" };
    json!({ "ready": false, "state": state, "vm": vm })
}

fn free_space(dir: &Path) -> Option<u64> {
    let disks = sysinfo::Disks::new_with_refreshed_list();
    let dir = dir.to_string_lossy().to_lowercase();
    disks
        .list()
        .iter()
        .filter(|d| dir.starts_with(&d.mount_point().to_string_lossy().to_lowercase()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| d.available_space())
}

async fn distro_installed() -> bool {
    crate::runner::distributions(false).await.is_ok_and(|list| list.iter().any(|d| d == DISTRO))
}

async fn launch_registered() -> bool {
    run("reg.exe", &args(["query", RUN_KEY, "/v", "Naru"]), Opts::timeout(10)).await.is_ok_and(|o| o.code == Some(0))
}

async fn status() -> ApiResult {
    let config = app_config();
    let (wsl, virt) = tokio::join!(wsl_state(), virtualization());
    let installed = wsl["installed"] == true && distro_installed().await;
    let current = data().to_path_buf();
    Ok(Json(json!({
        "onboarded": config.onboarded,
        "packaged": SHELL.get().is_some(),
        "launchAtLogin": SHELL.get().is_some() && launch_registered().await,
        "dataDir": current,
        "defaultDataDir": default_data(),
        "port": app_port(),
        "defaultPort": DEFAULT_PORT,
        // The WSL disk lives in the data folder, so it can only move before the runtime is installed.
        "dataDirLocked": installed,
        "freeBytes": free_space(&current),
        "wsl": wsl,
        "virtualization": virt,
        "runtimeInstalled": installed,
    })))
}

fn validate_dir(raw: &str) -> Result<PathBuf> {
    let path = PathBuf::from(raw.trim());
    if !path.is_absolute() || raw.len() > 1024 || raw.contains(['\0', '\r', '\n']) {
        return Err(invalid("데이터 폴더는 드라이브부터 시작하는 전체 경로로 입력해 주세요."));
    }
    std::fs::create_dir_all(&path).map_err(|e| invalid(format!("폴더를 만들 수 없습니다: {e}")))?;
    #[cfg(windows)]
    crate::security::winacl::harden_owner_only_dir(&path)
        .map_err(|e| invalid(format!("데이터 폴더 접근 권한을 설정할 수 없습니다: {e}")))?;
    let probe = path.join(format!(".naru-write-test-{}", std::process::id()));
    std::fs::write(&probe, b"ok").map_err(|e| invalid(format!("폴더에 쓸 수 없습니다: {e}")))?;
    let _ = std::fs::remove_file(probe);
    Ok(path)
}

/// The screen port and the next one (extension screens) must be free and clear of the Kubernetes API port.
async fn validate_port(raw: &Value) -> Result<u16> {
    let port = raw
        .as_u64()
        .filter(|p| (1024..=65534).contains(p))
        .ok_or_else(|| invalid("포트는 1024부터 65534 사이의 숫자로 입력해 주세요."))? as u16;
    let kubernetes = crate::state::settings().await?.kubernetes.port;
    if port == kubernetes || port + 1 == kubernetes {
        return Err(invalid(format!("Kubernetes API 포트 {kubernetes}와 겹치지 않는 번호를 골라 주세요.")));
    }
    if port != app_port() {
        for p in [port, port + 1] {
            if std::net::TcpListener::bind(("127.0.0.1", p)).is_err() {
                return Err(invalid(format!("포트 {p}를 다른 프로그램이 사용하고 있습니다. 다른 번호를 골라 주세요.")));
            }
            if let Err(e) = std::net::TcpListener::bind(("::1", p)) {
                if !matches!(e.kind(), std::io::ErrorKind::AddrNotAvailable | std::io::ErrorKind::Unsupported) {
                    return Err(invalid(format!("포트 {p} (IPv6)를 다른 프로그램이 사용하고 있습니다. 다른 번호를 골라 주세요.")));
                }
            }
        }
    }
    Ok(port)
}

fn launch_value(shell: &Shell) -> String {
    format!("\"{}\" --background", shell.executable.display())
}

/// Puts the login start entry back when app.json still asks for it: an installer run without `/UPDATE`
/// (a manual reinstall, or an update from an older Naru) uninstalls first and deletes the Run value,
/// and a new install folder leaves it pointing at an executable that is gone.
pub async fn restore_launch() -> Result<()> {
    let Some(shell) = SHELL.get() else { return Ok(()) };
    if !app_config().launch_at_login {
        return Ok(());
    }
    let out = run("reg.exe", &args(["query", RUN_KEY, "/v", "Naru"]), Opts::timeout(10)).await?;
    let current = out.code == Some(0) && out.stdout.to_lowercase().contains(&launch_value(shell).to_lowercase());
    if !current {
        set_launch(true).await?;
    }
    Ok(())
}

async fn set_launch(enabled: bool) -> Result<()> {
    let shell = SHELL.get().ok_or_else(|| invalid("설치된 Naru 앱에서만 로그인 시 자동 시작을 설정할 수 있습니다."))?;
    if enabled {
        let value = launch_value(shell);
        command("reg.exe", &args(["add", RUN_KEY, "/v", "Naru", "/t", "REG_SZ", "/d", &value, "/f"]), Opts::timeout(10)).await?;
    } else if launch_registered().await {
        command("reg.exe", &args(["delete", RUN_KEY, "/v", "Naru", "/f"]), Opts::timeout(10)).await?;
    }
    Ok(())
}

/// Login start after setup, from the settings screen: only the installed app has an executable to register.
async fn get_launch() -> ApiResult {
    let packaged = SHELL.get().is_some();
    Ok(Json(json!({ "packaged": packaged, "enabled": packaged && launch_registered().await })))
}

async fn put_launch(Json(body): Json<Value>) -> ApiResult {
    let enabled = body["enabled"].as_bool().ok_or_else(|| invalid("로그인 시 시작 여부를 확인해 주세요."))?;
    set_launch(enabled).await?;
    let mut config = app_config();
    config.launch_at_login = enabled;
    atomic_json(&app_file(), &config).await?;
    ok()
}

async fn save(Json(body): Json<Value>) -> ApiResult {
    let known = body.as_object().is_some_and(|o| o.keys().all(|k| ["dataDir", "launchAtLogin", "port"].contains(&k.as_str())));
    if !known {
        return Err(invalid("온보딩 설정 항목을 확인해 주세요.").into());
    }
    let mut config: AppConfig = app_config();
    let mut restart = false;
    if let Some(raw) = body.get("dataDir").filter(|v| !v.is_null()) {
        let raw = raw.as_str().ok_or_else(|| invalid("데이터 폴더 경로를 확인해 주세요."))?;
        let wanted = validate_dir(raw)?;
        if !distro_installed().await && free_space(&wanted).is_some_and(|free| free < MIN_FREE) {
            return Err(invalid("이 드라이브는 여유 공간이 10GB보다 적습니다. 공간이 넉넉한 드라이브의 폴더를 골라 주세요.").into());
        }
        if wanted != data() {
            if distro_installed().await {
                return Err(invalid("런타임을 설치한 뒤에는 데이터 폴더를 옮길 수 없습니다.").into());
            }
            if std::env::var_os("NARU_DATA_DIR").is_some() {
                return Err(invalid("NARU_DATA_DIR 개발 설정이 데이터 폴더를 고정하고 있습니다.").into());
            }
            restart = true;
        }
        config.data_dir = (wanted != default_data()).then(|| wanted.to_string_lossy().into_owned());
    }
    if let Some(raw) = body.get("port").filter(|v| !v.is_null()) {
        let port = validate_port(raw).await?;
        // The server listens on the port it started with, so a new one takes effect after a restart.
        if port != app_port() {
            restart = true;
        }
        config.port = (port != DEFAULT_PORT).then_some(port);
    }
    if let Some(enabled) = body.get("launchAtLogin").and_then(Value::as_bool) {
        set_launch(enabled).await?;
        config.launch_at_login = enabled;
    }
    atomic_json(&app_file(), &config).await?;
    // The data folder and port are fixed for the life of the process. The desktop app restarts itself;
    // a development server has to be restarted by hand.
    let automatic = restart && SHELL.get().is_some();
    if automatic {
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            (SHELL.get().unwrap().restart)();
        });
    }
    Ok(Json(json!({ "ok": true, "restart": restart, "manualRestart": restart && !automatic })))
}

/// Installs WSL with administrator rights. Windows asks for consent and usually needs a reboot afterwards.
async fn install_wsl() -> ApiResult {
    // The reboot comes before the storage step, so start at login now; setup then reopens by itself.
    // The storage step can still turn it off.
    if SHELL.get().is_some() && !launch_registered().await {
        set_launch(true).await?;
        let mut config = app_config();
        config.launch_at_login = true;
        atomic_json(&app_file(), &config).await?;
    }
    let out = powershell("naru-install-wsl.ps1", Opts::timeout(30 * 60))
        .await
        .map_err(|e| anyhow!("WSL 설치를 시작하지 못했습니다. 관리자 승인 창을 확인해 주세요. ({e})"))?;
    let code: i64 = out.trim().parse().unwrap_or(-1);
    let wsl = wsl_state().await;
    // Run again on an installed WSL, the same command turns on the Virtual Machine Platform, which also needs a restart.
    let restart = wsl["installed"] != true || code == 3010 || reboot_pending().await;
    Ok(Json(json!({ "exitCode": code, "wsl": wsl, "restartRequired": restart })))
}

async fn mark_onboarded() -> Result<()> {
    let mut config = app_config();
    config.onboarded = true;
    atomic_json(&app_file(), &config).await
}

async fn complete() -> ApiResult {
    mark_onboarded().await?;
    ok()
}

/// Whether setup is done. An install from before onboarding existed (runtime present, no app.json) counts as done.
pub async fn onboarded() -> bool {
    if app_config().onboarded {
        return true;
    }
    if !app_file().exists() && distro_installed().await {
        return mark_onboarded().await.is_ok();
    }
    false
}

/// The quick check the screens make on every start; the full status runs slower system probes.
async fn state() -> ApiResult {
    Ok(Json(json!({ "onboarded": onboarded().await, "packaged": SHELL.get().is_some() })))
}

/// Checks, through the proxy being set up, that every server the chosen setup downloads from answers.
async fn network(Json(body): Json<Value>) -> ApiResult {
    let proxy: crate::state::Proxy = serde_json::from_value(body["proxy"].clone()).map_err(|e| invalid(e.to_string()))?;
    let client = crate::runtime::proxied_client(&proxy, std::time::Duration::from_secs(20)).map_err(|e| invalid(e.to_string()))?;
    let mut targets = vec![("Alpine Linux", crate::runtime::BASE_URL.to_string())];
    if body["installCli"] == true {
        targets.push(("Docker", "https://download.docker.com/win/static/stable/x86_64/".into()));
        targets.push(("GitHub", "https://github.com/docker/compose/releases".into()));
        targets.push(("Kubernetes", "https://dl.k8s.io/release/stable.txt".into()));
    }
    if body["kubernetes"] == true {
        targets.push(("GitHub", "https://github.com/k3s-io/k3s/releases".into()));
    }
    let mut seen = std::collections::HashSet::new();
    targets.retain(|(name, _)| seen.insert(*name));
    let checks = targets.into_iter().map(|(name, url)| {
        let client = &client;
        async move {
        let outcome = client.head(&url).send().await;
        let (ok, detail) = match outcome {
            Ok(r) if r.status().is_success() || r.status().is_redirection() => (true, Value::Null),
            Ok(r) => (false, format!("HTTP {}", r.status().as_u16()).into()),
            Err(e) => (false, crate::runtime::download_error(e).to_string().into()),
        };
        json!({ "name": name, "url": url, "ok": ok, "detail": detail })
        }
    });
    // Together, so a blocked network answers after one timeout instead of one per server.
    let results = futures_util::future::join_all(checks).await;
    let ok = results.iter().all(|r| r["ok"] == true);
    Ok(Json(json!({ "ok": ok, "results": results })))
}

/// Ends the app when setup cannot continue on this PC.
async fn quit() -> ApiResult {
    if SHELL.get().is_none() {
        return Err(invalid("개발 서버는 직접 종료해 주세요.").into());
    }
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        (SHELL.get().unwrap().quit)();
    });
    ok()
}

pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/api/onboarding/state", get(state))
        .route("/api/onboarding/network", post(network))
        .route("/api/app/quit", post(quit))
        .route("/api/app/launch-at-login", get(get_launch).put(put_launch))
        .route("/api/onboarding", get(status).put(save))
        .route("/api/onboarding/wsl", post(install_wsl))
        .route("/api/onboarding/complete", post(complete))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_partition_is_always_the_windows_hypervisor() {
        let (vendor, root) = hypervisor();
        println!("hypervisor {vendor:?} root {root}");
        assert!(!root || vendor.as_deref() == Some("Microsoft Hv"));
        assert_eq!(vm_name("VBoxVBoxVBox"), "VirtualBox");
    }
}
