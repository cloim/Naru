//! The WSL virtual disk: usage and compaction via an elevated in-app helper using Windows VirtDisk API.
use crate::engine;
use crate::runner::{args, command, distributions, maintenance_file, wsl, Log, Opts};
use crate::runtime;
use crate::state::{atomic_json, data, read_json, DISTRO};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::{Duration, Instant};

const GB: u64 = 1024 * 1024 * 1024;
/// Reclaiming less than this is not worth stopping the engine.
pub const MIN_RECLAIM: u64 = GB;
const UAC_TIMEOUT: Duration = Duration::from_secs(120);
const COMPACT_TIMEOUT: Duration = Duration::from_secs(3600);
/// How long the approved helper waits for the engine to stop, in seconds.
const GO_TIMEOUT: Duration = Duration::from_secs(300);

fn vhdx() -> PathBuf {
    data().join("wsl").join("ext4.vhdx")
}
/// Containers running before a compaction. It outlives the job so an interrupted compaction recovers on the next start.
fn restore_file() -> PathBuf {
    data().join("restore.json")
}
fn record_file() -> PathBuf {
    data().join("compaction.json")
}
fn gb(bytes: u64) -> String {
    format!("{:.1}GB", bytes as f64 / GB as f64)
}

/// A compaction that cannot help right now: recorded as skipped, not failed.
#[derive(Debug)]
struct Skipped(String);

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Skipped {}

/// The virtual disk file size and the space used inside it. Usage needs the engine running.
pub async fn disk_usage() -> Result<Value> {
    let file = tokio::fs::metadata(vhdx()).await?.len();
    if !distributions(true).await?.iter().any(|d| d == DISTRO) {
        return Ok(json!({ "file": file, "used": null, "reclaimable": null }));
    }
    let df = wsl(&args(["df", "-k", "/"]), Opts::default()).await?;
    let used: u64 = df
        .lines()
        .nth(1)
        .and_then(|l| l.split_whitespace().nth(2))
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| anyhow!("디스크 사용량을 읽을 수 없습니다."))?;
    let used = used * 1024;
    Ok(json!({ "file": file, "used": used, "reclaimable": file.saturating_sub(used) }))
}

/// The last compaction attempt, for the settings screen.
pub async fn last_compaction() -> Option<Value> {
    read_json(&record_file(), None).await.ok()
}

/// Whether the distribution let go of the disk. While attached, opening it for writing fails.
async fn released(wait: Duration) -> Result<bool> {
    let until = Instant::now() + wait;
    loop {
        match std::fs::OpenOptions::new().read(true).write(true).open(vhdx()) {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32) => {
                if Instant::now() > until {
                    return Ok(false);
                }
            }
            Err(e) => return Err(e.into()),
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[derive(Debug)]
struct DiskBusy;

/// Validates that a pipe name matches `\\.\pipe\naru-compact-<32 hex chars>`.
fn valid_pipe_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix(r"\\.\pipe\naru-compact-") else {
        return false;
    };
    suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Validates a VHDX path before an elevated helper touches it:
/// - Must be a plain local drive path (`X:\...\wsl\ext4.vhdx`), no UNC/device prefix, no `..`, no control chars.
/// - On Windows, no component from the root down to `ext4.vhdx` may be a symlink/junction (reparse point).
fn validate_vhdx_path(path: &Path) -> Result<()> {
    let raw = path.to_str().ok_or_else(|| anyhow!("잘못된 디스크 경로입니다."))?;
    if raw.chars().any(|c| c.is_control()) {
        bail!("디스크 경로에 제어 문자가 포함되어 있습니다.");
    }
    let mut comps = path.components();
    match comps.next() {
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)) => {}
        _ => bail!("로컬 드라이브 경로의 VHDX 파일만 압축할 수 있습니다."),
    }
    if !matches!(comps.next(), Some(Component::RootDir)) {
        bail!("절대 경로의 VHDX 파일만 압축할 수 있습니다.");
    }
    for c in comps {
        if matches!(c, Component::ParentDir | Component::CurDir) {
            bail!("상대 경로 세그먼트는 허용되지 않습니다.");
        }
    }
    let file_ok = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("ext4.vhdx"));
    let parent_ok = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("wsl"));
    if !file_ok || !parent_ok {
        bail!("Naru WSL 디스크(wsl\\ext4.vhdx)만 압축할 수 있습니다.");
    }

    #[cfg(windows)]
    {
        use crate::security::winacl::wide;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
        };
        let mut cur = PathBuf::new();
        for comp in path.components() {
            cur.push(comp);
            if matches!(comp, Component::Prefix(_) | Component::RootDir) {
                continue;
            }
            let attrs = unsafe { GetFileAttributesW(wide(&cur).as_ptr()) };
            if attrs == INVALID_FILE_ATTRIBUTES {
                bail!("디스크 경로를 확인할 수 없습니다: {}", cur.display());
            }
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                bail!("심볼릭 링크 또는 정션이 포함된 경로는 압축할 수 없습니다: {}", cur.display());
            }
        }
        let attrs = unsafe { GetFileAttributesW(wide(path).as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            bail!("유효한 VHDX 파일이 아닙니다.");
        }
        // Verify that both the `wsl` directory and `ext4.vhdx` are owned by the current user, Administrators, or SYSTEM.
        if let Some(parent) = path.parent() {
            crate::security::winacl::verify_path_owner_is_trusted(parent)?;
        }
        crate::security::winacl::verify_path_owner_is_trusted(path)?;
        #[cfg(not(test))]
        {
            let expected = data().join("wsl").join("ext4.vhdx");
            let same = expected
                .to_str()
                .is_some_and(|e| e.eq_ignore_ascii_case(raw));
            if !same {
                bail!("현재 Naru 데이터 폴더의 VHDX 파일만 압축할 수 있습니다.");
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
mod elevated_ipc {
    use super::*;
    use crate::security::winacl::{current_user_sid, wide, SecurityDescriptor};
    use std::io::{BufRead, BufReader, Write};
    use std::ptr::null_mut;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as AsyncBufReader};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, ERROR_SUCCESS, HANDLE};
    use windows_sys::Win32::Storage::Vhd::{
        AttachVirtualDisk, CompactVirtualDisk, DetachVirtualDisk, OpenVirtualDisk,
        ATTACH_VIRTUAL_DISK_FLAG_NO_DRIVE_LETTER, ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY,
        ATTACH_VIRTUAL_DISK_PARAMETERS, ATTACH_VIRTUAL_DISK_VERSION_1, COMPACT_VIRTUAL_DISK_FLAG_NONE,
        COMPACT_VIRTUAL_DISK_PARAMETERS, COMPACT_VIRTUAL_DISK_VERSION_1, DETACH_VIRTUAL_DISK_FLAG_NONE,
        OPEN_VIRTUAL_DISK_FLAG_NO_PARENTS, OPEN_VIRTUAL_DISK_PARAMETERS, OPEN_VIRTUAL_DISK_RW_DEPTH_DEFAULT,
        OPEN_VIRTUAL_DISK_VERSION_1, VIRTUAL_DISK_ACCESS_ATTACH_RO, VIRTUAL_DISK_ACCESS_GET_INFO,
        VIRTUAL_DISK_ACCESS_METAOPS, VIRTUAL_STORAGE_TYPE, VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
        VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    /// The approved elevated helper connected over a private named pipe. Nothing has stopped yet.
    pub(super) struct Elevated {
        reader: AsyncBufReader<tokio::io::ReadHalf<NamedPipeServer>>,
        writer: tokio::io::WriteHalf<NamedPipeServer>,
    }

    impl Elevated {
        pub(super) async fn cancel(mut self) {
            let _ = self.writer.write_all(b"cancel\n").await;
            let _ = self.writer.flush().await;
        }

        pub(super) async fn run(mut self, target: &Path, log: &Log) -> Result<(), (anyhow::Error, Option<DiskBusy>)> {
            let cmd = format!("go {}\n", target.display());
            self.writer.write_all(cmd.as_bytes()).await.map_err(|e| (e.into(), None))?;
            self.writer.flush().await.map_err(|e| (e.into(), None))?;
            log("압축을 시작했습니다. 디스크 크기에 따라 몇 분 걸립니다.\n");

            let mut line = String::new();
            let read = tokio::time::timeout(COMPACT_TIMEOUT, self.reader.read_line(&mut line)).await;
            match read {
                Err(_) => Err((
                    anyhow!("압축 제한 시간을 넘었습니다. 압축이 끝난 뒤 설정에서 엔진을 직접 시작해 주세요."),
                    Some(DiskBusy),
                )),
                Ok(Err(e)) => Err((anyhow!("압축 도우미 통신 오류: {e}"), None)),
                Ok(Ok(0)) => Err((anyhow!("관리자 권한 압축 도우미가 예기치 않게 종료되었습니다."), None)),
                Ok(Ok(_)) => {
                    let msg = line.trim();
                    if msg == "ok" {
                        Ok(())
                    } else if msg == "expired" {
                        Err((anyhow!("엔진 종료가 늦어져 관리자 권한 작업이 끝났습니다. 다시 시도해 주세요."), None))
                    } else if let Some(err) = msg.strip_prefix("err ") {
                        Err((anyhow!("디스크 압축이 실패했습니다: {err}"), None))
                    } else {
                        Err((anyhow!("디스크 압축 도우미 응답을 해석할 수 없습니다: {msg}"), None))
                    }
                }
            }
        }
    }

    /// Creates a single-instance named pipe restricted to the current user, Administrators and SYSTEM.
    pub(super) fn create_private_pipe(pipe_name: &str) -> Result<NamedPipeServer> {
        let sid = current_user_sid()?;
        let sd = SecurityDescriptor::from_sddl(&format!("D:P(A;;GA;;;{sid})(A;;GA;;;BA)(A;;GA;;;SY)"))?;
        let mut sa = sd.security_attributes();
        let server = unsafe {
            ServerOptions::new()
                .first_pipe_instance(true)
                .max_instances(1)
                .create_with_security_attributes_raw(
                    pipe_name,
                    (&mut sa as *mut windows_sys::Win32::Security::SECURITY_ATTRIBUTES).cast(),
                )?
        };
        Ok(server)
    }

    fn launch_elevated(exe: &Path, pipe_name: &str) -> Result<()> {
        let verb = wide("runas");
        let file = wide(exe);
        let params = wide(format!("--compact-disk {pipe_name}"));
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC,
            hwnd: null_mut(),
            lpVerb: verb.as_ptr(),
            lpFile: file.as_ptr(),
            lpParameters: params.as_ptr(),
            lpDirectory: null_mut(),
            nShow: SW_HIDE,
            hInstApp: null_mut(),
            lpIDList: null_mut(),
            lpClass: null_mut(),
            hkeyClass: null_mut(),
            dwHotKey: 0,
            Anonymous: unsafe { std::mem::zeroed() },
            hProcess: null_mut(),
        };
        let ok = unsafe { ShellExecuteExW(&mut sei) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_CANCELLED {
                bail!("관리자 권한 승인이 취소되었습니다. 엔진은 그대로 실행 중입니다.");
            }
            bail!("관리자 권한을 요청하지 못했습니다 (오류 코드 {err}).");
        }
        Ok(())
    }

    pub(super) async fn wait_for_helper(server: NamedPipeServer, timeout: Duration) -> Result<Elevated> {
        tokio::time::timeout(timeout, server.connect())
            .await
            .map_err(|_| anyhow!("관리자 권한 승인 시간이 지났습니다. 엔진은 그대로 실행 중입니다."))??;
        let (rx, tx) = tokio::io::split(server);
        let mut reader = AsyncBufReader::new(rx);
        let mut started = String::new();
        tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut started))
            .await
            .map_err(|_| anyhow!("관리자 권한 도우미가 응답하지 않습니다."))??;
        if started.trim() != "started" {
            bail!("관리자 권한 도우미 초기화에 실패했습니다.");
        }
        Ok(Elevated { reader, writer: tx })
    }

    /// Requests UAC elevation for the current executable's `--compact-disk` helper before stopping the engine.
    /// No batch file or diskpart script is ever written to disk.
    pub(super) async fn elevate(log: &Log) -> Result<Elevated> {
        let pipe_name = format!(r"\\.\pipe\naru-compact-{}", hex::encode(rand::random::<[u8; 16]>()));
        let server = create_private_pipe(&pipe_name)?;
        let exe = std::env::current_exe()?;
        log("관리자 권한 승인 창(UAC)이 PC 화면에 뜹니다. 2분 안에 승인해 주세요. 승인 전에는 엔진을 멈추지 않습니다.\n");
        // ShellExecuteExW blocks until the UAC dialog is answered; run it on a blocking thread.
        let pipe_clone = pipe_name.clone();
        tokio::task::spawn_blocking(move || launch_elevated(&exe, &pipe_clone)).await??;
        let elevated = wait_for_helper(server, UAC_TIMEOUT).await?;
        log("관리자 권한을 받았습니다. 엔진을 멈춥니다.\n");
        Ok(elevated)
    }

    /// Compacts a VHDX file directly via Windows VirtDisk API (no cmd.exe, no diskpart script file).
    fn compact_vhdx_native(path: &Path) -> Result<()> {
        let storage_type = VIRTUAL_STORAGE_TYPE {
            DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_VHDX,
            VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
        };
        let mut open_params: OPEN_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
        open_params.Version = OPEN_VIRTUAL_DISK_VERSION_1;
        open_params.Anonymous.Version1.RWDepth = OPEN_VIRTUAL_DISK_RW_DEPTH_DEFAULT;

        let w_path = wide(path);
        let mut handle: HANDLE = null_mut();
        let rc = unsafe {
            OpenVirtualDisk(
                &storage_type,
                w_path.as_ptr(),
                VIRTUAL_DISK_ACCESS_ATTACH_RO | VIRTUAL_DISK_ACCESS_GET_INFO | VIRTUAL_DISK_ACCESS_METAOPS,
                OPEN_VIRTUAL_DISK_FLAG_NO_PARENTS,
                &open_params,
                &mut handle,
            )
        };
        if rc != ERROR_SUCCESS {
            bail!("OpenVirtualDisk 실패 (Win32 오류 {rc})");
        }

        let mut attach_params: ATTACH_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
        attach_params.Version = ATTACH_VIRTUAL_DISK_VERSION_1;
        let attach_rc = unsafe {
            AttachVirtualDisk(
                handle,
                null_mut(),
                ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY | ATTACH_VIRTUAL_DISK_FLAG_NO_DRIVE_LETTER,
                0,
                &attach_params,
                null_mut(),
            )
        };
        if attach_rc != ERROR_SUCCESS {
            unsafe { CloseHandle(handle) };
            bail!("AttachVirtualDisk 실패 (Win32 오류 {attach_rc})");
        }

        let mut compact_params: COMPACT_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
        compact_params.Version = COMPACT_VIRTUAL_DISK_VERSION_1;
        let compact_rc = unsafe {
            CompactVirtualDisk(handle, COMPACT_VIRTUAL_DISK_FLAG_NONE, &compact_params, null_mut())
        };

        let _ = unsafe { DetachVirtualDisk(handle, DETACH_VIRTUAL_DISK_FLAG_NONE, 0) };
        unsafe { CloseHandle(handle) };

        if compact_rc != ERROR_SUCCESS {
            bail!("CompactVirtualDisk 실패 (Win32 오류 {compact_rc})");
        }
        Ok(())
    }

    /// Entry point for the elevated `naru.exe --compact-disk <pipe>` helper.
    pub fn run_elevated_helper(pipe_name: &str) -> i32 {
        run_elevated_helper_with(pipe_name, GO_TIMEOUT, compact_vhdx_native)
    }

    pub(super) fn run_elevated_helper_with(
        pipe_name: &str,
        go_timeout: Duration,
        compact_fn: impl FnOnce(&Path) -> Result<()> + Send + 'static,
    ) -> i32 {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT};

        if !valid_pipe_name(pipe_name) {
            return 1;
        }
        // Connect with SECURITY_ANONYMOUS so a squatting pipe server can never impersonate the elevated token.
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS)
            .open(pipe_name)
        else {
            return 1;
        };
        // Verify that the pipe server process belongs to the current user, Administrators, or SYSTEM.
        if crate::security::winacl::verify_pipe_server_is_trusted(file.as_raw_handle() as _).is_err() {
            return 1;
        }
        let Ok(mut writer) = file.try_clone() else {
            return 1;
        };
        if writer.write_all(b"started\n").is_err() || writer.flush().is_err() {
            return 1;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(file.take(4096));
            let mut line = String::new();
            let res = reader.read_line(&mut line).map(|n| if n == 0 { None } else { Some(line) });
            let _ = tx.send(res);
        });

        let command = match rx.recv_timeout(go_timeout) {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) | Ok(Err(_)) => return 2,
            Err(_) => {
                let _ = writer.write_all(b"expired\n");
                let _ = writer.flush();
                return 3;
            }
        };

        let trimmed = command.trim_end_matches(&['\r', '\n'][..]);
        if trimmed == "cancel" {
            return 2;
        }
        let Some(path_str) = trimmed.strip_prefix("go ") else {
            let _ = writer.write_all(b"err invalid command\n");
            let _ = writer.flush();
            return 1;
        };
        let target = Path::new(path_str);
        if let Err(e) = validate_vhdx_path(target) {
            let msg = format!("err {}\n", e.to_string().replace(['\r', '\n'], " "));
            let _ = writer.write_all(msg.as_bytes());
            let _ = writer.flush();
            return 1;
        }
        match compact_fn(target) {
            Ok(()) => {
                let _ = writer.write_all(b"ok\n");
                let _ = writer.flush();
                0
            }
            Err(e) => {
                let msg = format!("err {}\n", e.to_string().replace(['\r', '\n'], " "));
                let _ = writer.write_all(msg.as_bytes());
                let _ = writer.flush();
                1
            }
        }
    }
}

#[cfg(windows)]
pub use elevated_ipc::run_elevated_helper;

#[cfg(not(windows))]
pub fn run_elevated_helper(_pipe_name: &str) -> i32 {
    1
}

async fn save_running() -> Result<usize> {
    let list = engine::list("containers").await?;
    let running: Vec<Value> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["State"] == "running")
        .map(|c| json!({ "id": c["Id"], "name": c["Names"][0] }))
        .collect();
    atomic_json(&restore_file(), &json!({ "since": crate::jobs::now(), "containers": running })).await?;
    Ok(running.len())
}

/// Starts the containers that ran before a compaction; restart policies only bring back some of them.
/// The engine start calls it, so a compaction that ended without restarting recovers on the next start too.
pub async fn restore_running(log: &Log) {
    let Ok(saved) = read_json::<Value>(&restore_file(), None).await else { return };
    let current = match engine::list("containers").await {
        Ok(current) => current,
        Err(e) => {
            log(&format!("압축 전에 실행 중이던 컨테이너를 확인하지 못했습니다: {e}\n"));
            return;
        }
    };
    for c in saved["containers"].as_array().into_iter().flatten() {
        let Some(id) = c["id"].as_str() else { continue };
        let name = c["name"].as_str().unwrap_or(id).trim_start_matches('/');
        let Some(state) = current.as_array().into_iter().flatten().find(|x| x["Id"] == id).map(|x| &x["State"]) else {
            log(&format!("{name}: 삭제되어 다시 시작하지 않습니다.\n"));
            continue;
        };
        if state == "running" {
            continue;
        }
        match engine::container_action(id, "start", log).await {
            Ok(_) => log(&format!("{name}: 다시 시작했습니다.\n")),
            Err(e) => log(&format!("{name}: 다시 시작하지 못했습니다: {e}\n")),
        }
    }
    let _ = tokio::fs::remove_file(restore_file()).await;
}

#[cfg(windows)]
async fn compact(log: &Log) -> Result<(u64, u64)> {
    let target = vhdx();
    validate_vhdx_path(&target)?;
    let before = disk_usage().await?;
    let (Some(file), Some(used), Some(reclaimable)) = (before["file"].as_u64(), before["used"].as_u64(), before["reclaimable"].as_u64())
    else {
        return Err(Skipped("엔진을 켠 상태에서 압축해 주세요.".into()).into());
    };
    if reclaimable < MIN_RECLAIM {
        return Err(Skipped(format!("돌려받을 공간이 {}뿐이라 압축하지 않습니다.", gb(reclaimable))).into());
    }
    log(&format!("디스크 파일 {}, 사용 {}\n", gb(file), gb(used)));
    log(&format!("{}\n", wsl(&args(["fstrim", "-v", "/"]), Opts::timeout(600)).await?));
    let elevated = elevated_ipc::elevate(log).await?;
    let mut elevated = Some(elevated);
    let result: Result<(), (anyhow::Error, Option<DiskBusy>)> = async {
        let count = save_running().await.map_err(|e| (e, None))?;
        log(&format!("실행 중인 컨테이너 {count}개를 기록했습니다. 압축 뒤 다시 시작합니다.\n"));
        // While this marker exists the server never wakes the distribution (runner::assert_distro_available).
        atomic_json(&maintenance_file(), &json!({ "pid": std::process::id(), "since": crate::jobs::now() }))
            .await
            .map_err(|e| (e, None))?;
        runtime::stop(log).await.map_err(|e| (e, None))?;
        if !released(Duration::from_secs(20)).await.map_err(|e| (e, None))? {
            log("Naru 배포판만 종료해서는 디스크가 풀리지 않아 WSL 전체를 종료합니다.\n");
            command("wsl.exe", &args(["--shutdown"]), Opts::timeout(60)).await.map_err(|e| (e, None))?;
            if !released(Duration::from_secs(30)).await.map_err(|e| (e, None))? {
                return Err((anyhow!("다른 프로세스가 디스크 파일을 쓰고 있어 압축하지 않았습니다."), None));
            }
        }
        elevated.take().unwrap().run(&target, log).await
    }
    .await;
    let _ = tokio::fs::remove_file(maintenance_file()).await;
    let busy = matches!(result, Err((_, Some(DiskBusy))));
    if !busy {
        if let Some(pending) = elevated.take() {
            pending.cancel().await;
        }
        log("엔진을 다시 시작합니다.\n");
        runtime::start(log).await?;
    }
    result.map_err(|(e, _)| e)?;
    let after = tokio::fs::metadata(&target).await?.len();
    log(&format!("압축 완료: {} → {} ({} 회수)\n", gb(file), gb(after), gb(file.saturating_sub(after))));
    Ok((file, after))
}

#[cfg(not(windows))]
async fn compact(_log: &Log) -> Result<(u64, u64)> {
    bail!("Windows에서만 디스크 압축을 지원합니다.")
}

pub async fn compact_disk(log: &Log) -> Result<()> {
    let at = crate::jobs::now();
    let outcome = compact(log).await;
    let record = match &outcome {
        Ok((before, after)) => json!({ "at": at, "trigger": "manual", "result": "done", "before": before, "after": after }),
        Err(e) => json!({
            "at": at,
            "trigger": "manual",
            "result": if e.downcast_ref::<Skipped>().is_some() { "skipped" } else { "failed" },
            "reason": e.to_string(),
        }),
    };
    let _ = atomic_json(&record_file(), &record).await;
    outcome.map(|_| ())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_validation_rejects_bad_names() {
        assert!(valid_pipe_name(r"\\.\pipe\naru-compact-0123456789abcdef0123456789abcdef"));
        assert!(!valid_pipe_name(r"\\.\pipe\other-0123456789abcdef0123456789abcdef"));
        assert!(!valid_pipe_name(r"\\.\pipe\naru-compact-short"));
        assert!(!valid_pipe_name(r"\\.\pipe\naru-compact-0123456789abcdef0123456789abcdeg"));
    }

    #[test]
    fn vhdx_path_validation_blocks_traversal_and_wrong_names() {
        assert!(validate_vhdx_path(Path::new(r"\\server\share\wsl\ext4.vhdx")).is_err());
        assert!(validate_vhdx_path(Path::new(r"C:\Naru\wsl\..\wsl\ext4.vhdx")).is_err());
        assert!(validate_vhdx_path(Path::new(r"C:\Naru\other\ext4.vhdx")).is_err());
        assert!(validate_vhdx_path(Path::new(r"C:\Naru\wsl\other.vhdx")).is_err());
        assert!(validate_vhdx_path(Path::new("C:\\Naru\\wsl\\ext4.vhdx\r\nclean")).is_err());
    }

    #[tokio::test]
    async fn helper_cancel_and_timeout_and_go_protocol() {
        // 1. Cancel path
        let pipe = format!(r"\\.\pipe\naru-compact-{}", hex::encode(rand::random::<[u8; 16]>()));
        let server = elevated_ipc::create_private_pipe(&pipe).unwrap();
        let p = pipe.clone();
        let helper = std::thread::spawn(move || {
            elevated_ipc::run_elevated_helper_with(&p, Duration::from_secs(10), |_| panic!("should not compact"))
        });
        let elevated = elevated_ipc::wait_for_helper(server, Duration::from_secs(5)).await.unwrap();
        elevated.cancel().await;
        assert_eq!(helper.join().unwrap(), 2);

        // 2. Timeout (expired) path
        let pipe = format!(r"\\.\pipe\naru-compact-{}", hex::encode(rand::random::<[u8; 16]>()));
        let server = elevated_ipc::create_private_pipe(&pipe).unwrap();
        let p = pipe.clone();
        let helper = std::thread::spawn(move || {
            elevated_ipc::run_elevated_helper_with(&p, Duration::from_millis(200), |_| panic!("should not compact"))
        });
        let elevated = elevated_ipc::wait_for_helper(server, Duration::from_secs(5)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(350)).await;
        let noop: Log = std::sync::Arc::new(|_| {});
        let err = elevated.run(Path::new(r"C:\dummy\wsl\ext4.vhdx"), &noop).await.unwrap_err().0;
        assert!(err.to_string().contains("엔진 종료가 늦어져"));
        assert_eq!(helper.join().unwrap(), 3);

        // 3. Go path with real temp wsl\ext4.vhdx file
        let dir = std::env::temp_dir().join(format!("naru-compact-test-{}", std::process::id())).join("wsl");
        std::fs::create_dir_all(&dir).unwrap();
        let vhdx_file = dir.join("ext4.vhdx");
        std::fs::write(&vhdx_file, b"stub").unwrap();
        let pipe = format!(r"\\.\pipe\naru-compact-{}", hex::encode(rand::random::<[u8; 16]>()));
        let server = elevated_ipc::create_private_pipe(&pipe).unwrap();
        let p = pipe.clone();
        let helper = std::thread::spawn(move || {
            elevated_ipc::run_elevated_helper_with(&p, Duration::from_secs(10), |_| Ok(()))
        });
        let elevated = elevated_ipc::wait_for_helper(server, Duration::from_secs(5)).await.unwrap();
        elevated.run(&vhdx_file, &noop).await.unwrap();
        assert_eq!(helper.join().unwrap(), 0);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
