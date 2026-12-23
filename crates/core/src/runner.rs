//! Child processes: one-shot commands, WSL calls into the naru distribution and detached workers.
use crate::context::local_only;
use crate::state::{data, DISTRO};
use anyhow::{anyhow, bail, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

pub type Log = Arc<dyn Fn(&str) + Send + Sync>;
/// Receives each output chunk; `true` marks stderr.
pub type OnOutput = Arc<dyn Fn(bool, &str) + Send + Sync>;

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone)]
pub struct Opts {
    pub timeout: Duration,
    pub input: Option<Vec<u8>>,
    pub log: Option<Log>,
    pub on_output: Option<OnOutput>,
    /// Receives the child pid so a caller can stop it early.
    pub on_spawn: Option<Arc<dyn Fn(u32) + Send + Sync>>,
    /// Also appends stderr to stdout, in arrival order.
    pub combine: bool,
    pub max_bytes: usize,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
}

impl Default for Opts {
    fn default() -> Self {
        Opts {
            timeout: Duration::from_secs(30),
            input: None,
            log: None,
            on_output: None,
            on_spawn: None,
            combine: false,
            max_bytes: 16 * 1024 * 1024,
            cwd: None,
            env: Vec::new(),
        }
    }
}

impl Opts {
    pub fn timeout(secs: u64) -> Opts {
        Opts { timeout: Duration::from_secs(secs), ..Opts::default() }
    }
    pub fn input(mut self, input: impl Into<Vec<u8>>) -> Opts {
        self.input = Some(input.into());
        self
    }
    pub fn log(mut self, log: &Log) -> Opts {
        self.log = Some(log.clone());
        self
    }
}

#[derive(Debug, Clone)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Exit code and output bytes exactly as the process wrote them, for file contents.
#[derive(Debug)]
pub struct RawOutput {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl From<RawOutput> for Output {
    fn from(raw: RawOutput) -> Output {
        Output { code: raw.code, stdout: clean(&raw.stdout), stderr: clean(&raw.stderr) }
    }
}

fn clean(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).replace('\0', "").trim().to_string()
}

pub fn tool_name(exe: &str) -> String {
    std::path::Path::new(exe)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| exe.to_string())
}

/// The program a bare tool name runs. Windows looks in the running exe's own folder before System32, so a
/// `wsl.exe`, `reg.exe` or `powershell.exe` placed next to Naru would run instead of the real one. A bare name
/// resolves to System32 first, then to absolute PATH entries other than Naru's own folder. A name with a path
/// is used as given; a tool found nowhere stays a bare name, so spawning it reports the usual error.
pub fn resolve(exe: &str) -> PathBuf {
    if exe.contains(['\\', '/']) {
        return PathBuf::from(exe);
    }
    #[cfg(windows)]
    {
        let own = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
        let path = std::env::var_os("PATH").unwrap_or_default();
        if let Some(found) = search_tool(exe, system_dir().as_deref(), &path, own.as_deref()) {
            return found;
        }
    }
    PathBuf::from(exe)
}

/// `C:\Windows\System32`, from the API rather than an environment variable.
#[cfg(windows)]
fn system_dir() -> Option<PathBuf> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 260];
    // SAFETY: the buffer and its length match; the call writes at most that many characters and returns the count.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    (n > 0 && n < buf.len()).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

fn search_tool(name: &str, system: Option<&Path>, path_var: &std::ffi::OsStr, own: Option<&Path>) -> Option<PathBuf> {
    let mut leaf = name.to_string();
    if Path::new(&leaf).extension().is_none() {
        leaf.push_str(".exe");
    }
    if let Some(system) = system {
        let candidate = if leaf.eq_ignore_ascii_case("powershell.exe") {
            system.join(r"WindowsPowerShell\v1.0\powershell.exe")
        } else {
            system.join(&leaf)
        };
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let key = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    let own = own.map(key);
    std::env::split_paths(path_var)
        .filter(|dir| dir.is_absolute() && own.as_deref() != Some(key(dir).as_str()))
        .map(|dir| dir.join(&leaf))
        .find(|p| p.is_file())
}

/// A blocking command for a Windows tool, resolved like [`resolve`].
pub fn system_command(exe: &str) -> std::process::Command {
    std::process::Command::new(resolve(exe))
}

/// One of Naru's own PowerShell scripts: installed beside the exe in `scripts`, or the source tree in a
/// development build run from `cargo test`.
pub fn script(name: &str) -> Result<PathBuf> {
    let installed = crate::state::root().join("scripts").join(name);
    if installed.is_file() {
        return Ok(installed);
    }
    #[cfg(debug_assertions)]
    {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts").join(name);
        if source.is_file() {
            return Ok(source);
        }
    }
    bail!("Naru 스크립트를 찾을 수 없습니다: {name}")
}

/// Runs a PowerShell script file from `scripts` with `-File`; values go in `opts.env`, never into the code.
/// Script text is never passed on the command line: a hidden PowerShell fed inline or encoded code is what
/// malware droppers do, and antivirus heuristics treat it that way.
pub async fn powershell(name: &str, opts: Opts) -> Result<String> {
    let file = script(name)?;
    let all = args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", &file.to_string_lossy()]);
    command("powershell.exe", &all, opts).await
}

/// Stops a process and its children without waiting for taskkill to complete.
pub fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = system_command("taskkill.exe")
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .creation_flags_no_window()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill").arg(pid.to_string()).spawn();
    }
}

/// Stops a process tree and waits until taskkill finishes so the root PID stays valid while
/// Windows walks its descendants (outer wsl.exe -> inner wsl.exe -> wslhost.exe).
pub fn kill_tree_sync(pid: u32) {
    #[cfg(windows)]
    {
        let _ = system_command("taskkill.exe")
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .creation_flags_no_window()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill").arg(pid.to_string()).status();
    }
}

/// Async counterpart of [`kill_tree_sync`] for Tokio tasks.
pub async fn kill_tree_async(pid: u32) {
    #[cfg(windows)]
    {
        let _ = hidden("taskkill.exe")
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill").arg(pid.to_string()).status().await;
    }
}

/// Owns a spawned child process without Tokio's `kill_on_drop(true)`.
///
/// On Windows, `wsl.exe` spawns a child `wsl.exe` and `wslhost.exe` (which holds a WSL `Relay`).
/// Terminating only the outer `wsl.exe` via `kill_on_drop(true)` races ahead of `taskkill /T`,
/// leaving orphaned `wslhost.exe`, `conhost.exe`, and WSL `Relay` processes behind.
/// `TreeChild` waits up to `grace` for graceful EOF exit and otherwise tears down the entire
/// process tree before the root handle is terminated.
pub struct TreeChild {
    child: Option<Child>,
    grace: Duration,
}

impl TreeChild {
    pub fn new(child: Child, grace: Duration) -> Self {
        Self { child: Some(child), grace }
    }

    pub fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut().and_then(|c| c.stdin.take())
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut().and_then(|c| c.stdout.take())
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.as_mut().and_then(|c| c.stderr.take())
    }

    /// Waits for normal exit; if the future is cancelled before completion, `Drop` still reaps the tree.
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let Some(child) = self.child.as_mut() else {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "child already reaped"));
        };
        let status = child.wait().await?;
        self.child = None;
        Ok(status)
    }

    /// Waits up to `grace` for graceful exit, then kills the full process tree and reaps the child.
    pub async fn shutdown(&mut self) {
        let Some(child) = self.child.as_mut() else { return };
        if matches!(child.try_wait(), Ok(Some(_))) {
            self.child = None;
            return;
        }
        if !self.grace.is_zero() && matches!(tokio::time::timeout(self.grace, child.wait()).await, Ok(Ok(_))) {
            self.child = None;
            return;
        }
        if let Some(pid) = child.id() {
            kill_tree_async(pid).await;
        }
        let _ = child.wait().await;
        self.child = None;
    }

    /// Immediately kills the full process tree and reaps the child.
    pub async fn kill_and_wait(&mut self) {
        let Some(child) = self.child.as_mut() else { return };
        if matches!(child.try_wait(), Ok(Some(_))) {
            self.child = None;
            return;
        }
        if let Some(pid) = child.id() {
            kill_tree_async(pid).await;
        }
        let _ = child.wait().await;
        self.child = None;
    }
}

impl Drop for TreeChild {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            reap_child(child, self.grace);
        }
    }
}

fn reap_child(mut child: Child, grace: Duration) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            if !grace.is_zero() && matches!(tokio::time::timeout(grace, child.wait()).await, Ok(Ok(_))) {
                return;
            }
            if let Some(pid) = child.id() {
                kill_tree_async(pid).await;
            }
            let _ = child.wait().await;
        });
    } else {
        if let Some(pid) = child.id() {
            kill_tree_sync(pid);
        }
        let _ = child.start_kill();
    }
}

trait NoWindow {
    fn creation_flags_no_window(&mut self) -> &mut Self;
}
impl NoWindow for std::process::Command {
    fn creation_flags_no_window(&mut self) -> &mut Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(CREATE_NO_WINDOW);
        }
        self
    }
}

pub fn hidden(exe: &str) -> Command {
    let mut cmd = Command::new(resolve(exe));
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Runs a command to completion and returns its exit code and output as trimmed text, whatever the code.
pub async fn run(exe: &str, args: &[String], opts: Opts) -> Result<Output> {
    Ok(run_raw(exe, args, opts).await?.into())
}

/// Like [`run`], but keeps the output bytes untouched.
pub async fn run_raw(exe: &str, args: &[String], mut opts: Opts) -> Result<RawOutput> {
    // Taken out first: the output pumps below clone `opts`, which must not copy a large upload.
    let input = opts.input.take();
    let mut cmd = hidden(exe);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("WSL_UTF8", "1");
    cmd.current_dir(opts.cwd.clone().unwrap_or_else(|| crate::state::root().to_path_buf()));
    for (k, v) in &opts.env {
        cmd.env(k, v);
    }
    let mut child = TreeChild::new(
        cmd.spawn().map_err(|e| anyhow!("{} 실행 실패: {e}", tool_name(exe)))?,
        Duration::ZERO,
    );
    let pid = child.id().unwrap_or(0);
    if let Some(on_spawn) = &opts.on_spawn {
        on_spawn(pid);
    }
    let mut stdin = child.take_stdin().ok_or_else(|| anyhow!("{} 표준 입력 파이프를 열 수 없습니다.", tool_name(exe)))?;
    tokio::spawn(async move {
        if let Some(input) = input {
            let _ = stdin.write_all(&input).await;
        }
        let _ = stdin.shutdown().await;
    });
    let shared = Arc::new(std::sync::Mutex::new((Vec::<u8>::new(), Vec::<u8>::new(), 0usize, false)));
    let pump = |stream: Box<dyn AsyncRead + Unpin + Send>, is_err: bool| {
        let shared = shared.clone();
        let opts = opts.clone();
        async move {
            let mut stream = stream;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let chunk = &buf[..n];
                {
                    let mut s = shared.lock().unwrap();
                    s.2 += n;
                    if s.2 > opts.max_bytes {
                        s.3 = true;
                        break;
                    }
                    if is_err {
                        s.1.extend_from_slice(chunk);
                        if opts.combine {
                            s.0.extend_from_slice(chunk);
                        }
                    } else {
                        s.0.extend_from_slice(chunk);
                    }
                }
                let text = String::from_utf8_lossy(chunk);
                if let Some(log) = &opts.log {
                    log(&text);
                }
                if let Some(on_output) = &opts.on_output {
                    on_output(is_err, &text);
                }
            }
        }
    };
    let stdout = child.take_stdout().ok_or_else(|| anyhow!("{} 표준 출력 파이프를 열 수 없습니다.", tool_name(exe)))?;
    let stderr = child.take_stderr().ok_or_else(|| anyhow!("{} 표준 오류 파이프를 열 수 없습니다.", tool_name(exe)))?;
    let out = pump(Box::new(stdout), false);
    let err = pump(Box::new(stderr), true);
    let finished = tokio::time::timeout(opts.timeout, async {
        tokio::join!(out, err);
        child.wait().await
    })
    .await;
    let status = match finished {
        Ok(status) => status?,
        Err(_) => {
            child.kill_and_wait().await;
            bail!("명령 제한 시간 {}초 초과: {}", opts.timeout.as_secs(), tool_name(exe));
        }
    };
    let overflowed = {
        let s = shared.lock().unwrap_or_else(|e| e.into_inner());
        s.3
    };
    if overflowed {
        child.kill_and_wait().await;
        bail!("출력 크기 제한을 초과했습니다.");
    }
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    Ok(RawOutput { code: status.code(), stdout: std::mem::take(&mut s.0), stderr: std::mem::take(&mut s.1) })
}

/// Runs a command and returns trimmed stdout; a non-zero exit becomes an error carrying its output.
pub async fn command(exe: &str, args: &[String], opts: Opts) -> Result<String> {
    checked(exe, run(exe, args, opts).await?)
}

/// Stdout of a finished command, or an error carrying its output when the exit code is not zero.
pub fn checked(exe: &str, output: Output) -> Result<String> {
    if output.code == Some(0) {
        return Ok(output.stdout);
    }
    let message = if !output.stderr.is_empty() {
        output.stderr
    } else if !output.stdout.is_empty() {
        output.stdout
    } else {
        format!("명령 실패 ({}): {exe}", output.code.map_or("signal".into(), |c| c.to_string()))
    };
    if tool_name(exe).eq_ignore_ascii_case("wsl.exe") && no_hypervisor(&message) {
        bail!(
            "Windows 하이퍼바이저가 실행되지 않아 WSL 2 엔진을 시작할 수 없습니다. \
             가상 머신 플랫폼 기능과 BIOS(또는 가상 머신 설정)의 가상화를 켠 뒤 PC를 다시 시작해 주세요. \
             VirtualBox 가상 머신에서는 WSL 2가 동작하지 않을 수 있으니 Hyper-V나 VMware를 권장합니다.\n\n{message}"
        );
    }
    bail!(message)
}

/// WSL errors that mean the Windows hypervisor is missing; the text is localized, the codes are not.
fn no_hypervisor(message: &str) -> bool {
    ["HCS_E_HYPERV_NOT_INSTALLED", "0x80370102", "WSL_E_VM_MODE_INVALID_STATE"].iter().any(|code| message.contains(code))
}

pub fn args<I: IntoIterator<Item = S>, S: Into<String>>(items: I) -> Vec<String> {
    items.into_iter().map(Into::into).collect()
}

/// While the disk is compacted, only the compaction job may touch the distribution: any wsl call would boot it.
pub fn maintenance_file() -> PathBuf {
    data().join("maintenance.json")
}

pub fn assert_distro_available() -> Result<()> {
    let Ok(text) = std::fs::read_to_string(maintenance_file()) else { return Ok(()) };
    let Some(pid) = serde_json::from_str::<serde_json::Value>(&text).ok().and_then(|v| v["pid"].as_u64()) else {
        return Ok(());
    };
    if pid as u32 != std::process::id() && process_alive(pid as u32) {
        bail!("디스크를 압축하는 중입니다. 끝나면 엔진이 다시 시작됩니다.");
    }
    Ok(())
}

pub fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        ok && code == STILL_ACTIVE as u32
    }
    #[cfg(not(windows))]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
}

/// Runs a command as root inside the naru distribution.
pub async fn wsl(cmd: &[String], opts: Opts) -> Result<String> {
    local_only()?;
    assert_distro_available()?;
    let mut all = args(["--distribution", DISTRO, "--user", "root", "--exec"]);
    all.extend_from_slice(cmd);
    command("wsl.exe", &all, opts).await
}

/// Like [`wsl`], but returns stdout byte for byte.
pub async fn wsl_bytes(cmd: &[String], opts: Opts) -> Result<Vec<u8>> {
    local_only()?;
    assert_distro_available()?;
    let mut all = args(["--distribution", DISTRO, "--user", "root", "--exec"]);
    all.extend_from_slice(cmd);
    checked_bytes("wsl.exe", run_raw("wsl.exe", &all, opts).await?)
}

/// Stdout bytes of a finished command, or the same error as [`checked`].
pub fn checked_bytes(exe: &str, output: RawOutput) -> Result<Vec<u8>> {
    if output.code == Some(0) {
        return Ok(output.stdout);
    }
    checked(exe, output.into()).map(String::into_bytes)
}

pub async fn wsl_sh(script: &str, opts: Opts) -> Result<String> {
    wsl(&args(["sh", "-c", script]), opts).await
}

/// Installed (or only running) WSL distributions. Listing never boots a distribution.
pub async fn distributions(running: bool) -> Result<Vec<String>> {
    let mut a = args(["--list", "--quiet"]);
    if running {
        a.push("--running".into());
    }
    let out = run("wsl.exe", &a, Opts::timeout(10)).await?;
    parse_distributions(&out)
}

/// A WSL with no distributions yet (a fresh install) exits with an error; that is an empty list.
/// The message is in the Windows display language, so only the error code identifies the case.
fn parse_distributions(out: &Output) -> Result<Vec<String>> {
    if out.code != Some(0) {
        let text = format!("{}\n{}", out.stdout, out.stderr);
        if text.contains("WSL_E_DEFAULT_DISTRO_NOT_FOUND") {
            return Ok(vec![]);
        }
        let message = if text.trim().is_empty() { "WSL 배포판 목록을 확인할 수 없습니다.".to_string() } else { text.trim().to_string() };
        bail!(message);
    }
    Ok(out.stdout.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
}

pub async fn distro_running() -> Result<bool> {
    Ok(distributions(true).await?.iter().any(|d| d == DISTRO))
}

/// Starts a process that outlives this one and any job object it belongs to.
/// WMI creates it outside our process tree, the same way the engine supervisor must survive a server restart.
pub async fn detached(exe: &str, cmd_args: &[String], cwd: Option<PathBuf>) -> Result<u32> {
    // Windows CommandLineToArgvW quoting. Never route user data through cmd.exe.
    let quote = |value: &str| -> String {
        if !value.is_empty() && !value.contains(|c: char| c.is_whitespace() || c == '"') {
            return value.to_string();
        }
        let mut out = String::from("\"");
        let mut backslashes = 0;
        for c in value.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    out.push_str(&"\\".repeat(backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    out.push_str(&"\\".repeat(backslashes));
                    out.push(c);
                    backslashes = 0;
                }
            }
        }
        out.push_str(&"\\".repeat(backslashes * 2));
        out.push('"');
        out
    };
    let line = std::iter::once(exe)
        .chain(cmd_args.iter().map(String::as_str))
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ");
    let dir = cwd.unwrap_or_else(|| crate::state::root().to_path_buf());
    // Values travel in the environment, so no PowerShell quoting applies to them.
    let mut opts = Opts::timeout(20);
    opts.env = vec![("NARU_DETACH_LINE".into(), line), ("NARU_DETACH_DIR".into(), dir.to_string_lossy().into_owned())];
    let out = powershell("naru-detached.ps1", opts).await?;
    out.trim().parse().map_err(|_| anyhow!("분리 실행 결과를 확인할 수 없습니다: {out}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn command_returns_stdout_and_errors_carry_stderr() {
        let ok = command("cmd.exe", &args(["/d", "/c", "echo hello"]), Opts::default()).await.unwrap();
        assert_eq!(ok, "hello");
        let err = command("cmd.exe", &args(["/d", "/c", "echo broken 1>&2 & exit 3"]), Opts::default())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "broken");
    }

    #[test]
    fn fresh_wsl_without_distributions_lists_nothing() {
        let out = |code, stdout: &str| Output { code: Some(code), stdout: stdout.into(), stderr: String::new() };
        assert_eq!(parse_distributions(&out(0, "naru\nUbuntu\n")).unwrap(), ["naru", "Ubuntu"]);
        let empty = "Linux용 Windows 하위 시스템에 설치된 배포가 없습니다.\n오류 코드: Wsl/WSL_E_DEFAULT_DISTRO_NOT_FOUND";
        assert!(parse_distributions(&out(-1, empty)).unwrap().is_empty());
        assert!(parse_distributions(&out(1, "something else failed")).is_err());
    }

    #[test]
    fn tools_never_come_from_the_exe_folder() {
        let base = std::env::temp_dir().join(format!("naru-resolve-{}", std::process::id()));
        let (system, own, other) = (base.join("system"), base.join("own"), base.join("other"));
        for dir in [&system, &own, &other, &system.join(r"WindowsPowerShell\v1.0")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for file in [own.join("wsl.exe"), own.join("ssh.exe"), other.join("ssh.exe"), system.join("wsl.exe")] {
            std::fs::write(file, "").unwrap();
        }
        std::fs::write(system.join(r"WindowsPowerShell\v1.0\powershell.exe"), "").unwrap();
        let path = std::env::join_paths([own.clone(), PathBuf::from("relative"), other.clone()]).unwrap();
        let find = |name| search_tool(name, Some(&system), &path, Some(&own));
        // System32 wins over Naru's own folder, with or without the extension.
        assert_eq!(find("wsl.exe"), Some(system.join("wsl.exe")));
        assert_eq!(find("wsl"), Some(system.join("wsl.exe")));
        assert_eq!(find("powershell.exe"), Some(system.join(r"WindowsPowerShell\v1.0\powershell.exe")));
        // Outside System32, PATH decides, skipping Naru's own folder even when PATH lists it.
        assert_eq!(find("ssh.exe"), Some(other.join("ssh.exe")));
        assert_eq!(find("missing.exe"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn real_tools_resolve_to_system32() {
        let system = system_dir().unwrap();
        assert_eq!(resolve("cmd.exe"), system.join("cmd.exe"));
        assert_eq!(resolve("reg"), system.join("reg.exe"));
        assert!(resolve("powershell.exe").is_file());
        assert_eq!(resolve(r"C:\tools\docker.exe"), PathBuf::from(r"C:\tools\docker.exe"));
        assert_eq!(resolve("naru-no-such-tool.exe"), PathBuf::from("naru-no-such-tool.exe"));
    }

    #[test]
    fn every_powershell_script_exists() {
        for name in ["naru-detached.ps1", "naru-virtualization.ps1", "naru-install-wsl.ps1", "naru-user-path.ps1"] {
            script(name).unwrap();
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn powershell_values_arrive_unquoted() {
        let mut opts = Opts::timeout(60);
        let line = r#"C:\Program Files\x.exe --name "a b" 'c' $env:PATH `n"#;
        opts.env = vec![("NARU_DETACH_LINE".into(), line.into()), ("NARU_DETACH_DIR".into(), r"C:\a (b)".into())];
        opts.env.push(("NARU_DETACH_DRY_RUN".into(), "1".into()));
        let out = powershell("naru-detached.ps1", opts).await.unwrap();
        assert_eq!(out.replace("\r\n", "\n"), format!("{line}\n{}", r"C:\a (b)"));
    }

    #[tokio::test]
    async fn command_times_out() {
        let err = command("powershell.exe", &args(["-NoProfile", "-Command", "Start-Sleep 5"]), Opts::timeout(1))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("제한 시간"), "{err}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn tree_child_drop_reaps_descendants() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let script = "$c = Start-Process -FilePath cmd.exe -ArgumentList '/d /c ping -n 30 127.0.0.1 >nul' -WindowStyle Hidden -PassThru; [Console]::Out.WriteLine($c.Id); [Console]::Out.Flush(); Start-Sleep 30";
        let spawned = hidden("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn powershell");
        let mut child = TreeChild::new(spawned, Duration::ZERO);
        let parent_pid = child.id().expect("parent pid");
        let stdout = child.take_stdout().expect("piped stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .expect("timed out waiting for grandchild pid")
            .expect("read grandchild pid");
        let grandchild_pid: u32 = line.trim().parse().expect("numeric grandchild pid");
        assert!(process_alive(parent_pid), "parent should be alive before drop");
        assert!(process_alive(grandchild_pid), "grandchild should be alive before drop");

        drop(reader);
        drop(child);

        for _ in 0..50 {
            if !process_alive(parent_pid) && !process_alive(grandchild_pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!process_alive(parent_pid), "parent {parent_pid} should be terminated");
        assert!(!process_alive(grandchild_pid), "grandchild {grandchild_pid} should be terminated");
    }
}
