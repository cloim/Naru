//! `naru-agent gpu-ldcache <rootfs>`: the GPU createContainer hook's work, done without trusting the image.
//!
//! The hook must register /usr/lib/wsl/lib in the container's ld cache, and only the image's own ldconfig
//! can write a glibc cache (the distribution is musl). The hook runs as root with every capability, before
//! the runtime isolates the container, so the image's ldconfig and the image's paths are never used there.
//! A child process instead gets new mount, PID, network, IPC and UTS namespaces, pivots into the container
//! root (bound nodev and nosuid), drops every capability with no_new_privs, and only then writes the
//! configuration file and runs ldconfig. Paths resolve inside the container root, so image symlinks
//! cannot point outside it, and what the image's ldconfig does stays inside the container.
use std::ffi::CString;
use std::time::{Duration, Instant};

const CONF_DIR: &str = "/etc/ld.so.conf.d";
const CONF: &str = "/etc/ld.so.conf.d/00-naru-wsl.conf";
const LDCONFIG: [&str; 2] = ["/sbin/ldconfig", "/usr/sbin/ldconfig"];
const TIMEOUT: Duration = Duration::from_secs(20);

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const CAP_VERSION_3: u32 = 0x2008_0522;
const SECBIT_NOROOT: libc::c_ulong = 1 << 0;
const SECBIT_NOROOT_LOCKED: libc::c_ulong = 1 << 1;
const SECBIT_NO_SETUID_FIXUP: libc::c_ulong = 1 << 2;
const SECBIT_NO_SETUID_FIXUP_LOCKED: libc::c_ulong = 1 << 3;
const SECBIT_KEEP_CAPS_LOCKED: libc::c_ulong = 1 << 5;
const SECBIT_NO_CAP_AMBIENT_RAISE: libc::c_ulong = 1 << 6;
const SECBIT_NO_CAP_AMBIENT_RAISE_LOCKED: libc::c_ulong = 1 << 7;
const SYS_CLOSE_RANGE: libc::c_long = 436;

fn c(path: &str) -> CString {
    CString::new(path).expect("path without NUL")
}

fn check(rc: libc::c_long, what: &str) -> Result<(), String> {
    if rc < 0 {
        return Err(format!("{what}: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Runs the hook for `root` and waits for it; failures are reported but never block the container.
pub fn run(root: &str) -> i32 {
    if !root.starts_with('/') || root.contains('\0') || !std::path::Path::new(root).is_dir() {
        eprintln!("gpu-ldcache: invalid root");
        return 2;
    }
    let flags = libc::CLONE_NEWNS | libc::CLONE_NEWPID | libc::CLONE_NEWNET | libc::CLONE_NEWIPC | libc::CLONE_NEWUTS;
    if let Err(e) = check(unsafe { libc::unshare(flags) } as libc::c_long, "unshare") {
        eprintln!("gpu-ldcache: {e}");
        return 1;
    }
    // The first child is PID 1 of the new PID namespace; killing it ends everything it started.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        eprintln!("gpu-ldcache: fork: {}", std::io::Error::last_os_error());
        return 1;
    }
    if pid == 0 {
        let error = sandbox(root).unwrap_err();
        eprintln!("gpu-ldcache: {error}");
        unsafe { libc::_exit(1) };
    }
    let started = Instant::now();
    loop {
        let mut status = 0;
        let rc = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if rc == pid {
            return if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 1 };
        }
        if rc < 0 {
            return 1;
        }
        if started.elapsed() > TIMEOUT {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
                libc::waitpid(pid, &mut status, 0);
            }
            eprintln!("gpu-ldcache: ldconfig timed out");
            return 1;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// In the child: confine, drop privileges, write the configuration and exec the image's ldconfig.
/// Returns only on failure.
fn sandbox(root: &str) -> Result<(), String> {
    let none = std::ptr::null::<libc::c_char>();
    let slash = c("/");
    let dot = c(".");
    let rootc = c(root);
    unsafe {
        // Nothing mounted here propagates back to the runtime's namespace.
        check(libc::mount(none, slash.as_ptr(), none, libc::MS_REC | libc::MS_PRIVATE, std::ptr::null()) as _, "make private")?;
        check(libc::mount(rootc.as_ptr(), rootc.as_ptr(), none, libc::MS_BIND | libc::MS_REC, std::ptr::null()) as _, "bind root")?;
        // Device nodes or setuid files the image ships stay inert.
        let remount = libc::MS_REMOUNT | libc::MS_BIND | libc::MS_NODEV | libc::MS_NOSUID;
        check(libc::mount(none, rootc.as_ptr(), none, remount, std::ptr::null()) as _, "remount root")?;
        check(libc::chdir(rootc.as_ptr()) as _, "chdir root")?;
        check(libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()), "pivot_root")?;
        // The old root is stacked under the new one; detach it so nothing outside stays reachable.
        check(libc::umount2(dot.as_ptr(), libc::MNT_DETACH) as _, "detach old root")?;
        check(libc::chdir(slash.as_ptr()) as _, "chdir /")?;
    }
    drop_privileges()?;
    close_descriptors();
    // From here paths resolve inside the container root, and writes need ordinary file permissions.
    unsafe { libc::umask(0o022) };
    let _ = std::fs::create_dir_all(CONF_DIR);
    if let Err(e) = std::fs::write(CONF, "/usr/lib/wsl/lib\n") {
        return Err(format!("write {CONF}: {e}"));
    }
    let Some(ldconfig) = LDCONFIG.iter().find(|p| is_executable(p)) else { return Err("ldconfig not found".into()) };
    let program = c(ldconfig);
    let argv = [program.as_ptr(), std::ptr::null()];
    let envp = [std::ptr::null::<libc::c_char>()];
    unsafe { libc::execve(program.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
    Err(format!("exec {ldconfig}: {}", std::io::Error::last_os_error()))
}

fn is_executable(path: &str) -> bool {
    let p = c(path);
    unsafe { libc::access(p.as_ptr(), libc::X_OK) == 0 }
}

/// Root without capabilities: no chroot, mount, ptrace of other users, raw devices or file-permission
/// overrides, and no way to regain them through exec or setuid files.
fn drop_privileges() -> Result<(), String> {
    unsafe {
        let bits = SECBIT_NOROOT
            | SECBIT_NOROOT_LOCKED
            | SECBIT_NO_SETUID_FIXUP
            | SECBIT_NO_SETUID_FIXUP_LOCKED
            | SECBIT_KEEP_CAPS_LOCKED
            | SECBIT_NO_CAP_AMBIENT_RAISE
            | SECBIT_NO_CAP_AMBIENT_RAISE_LOCKED;
        check(libc::prctl(libc::PR_SET_SECUREBITS, bits, 0, 0, 0) as _, "securebits")?;
        for cap in 0..64 {
            // Capabilities this kernel does not know answer EINVAL; the rest must drop.
            if libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL) {
                return Err(format!("drop capability {cap}: {}", std::io::Error::last_os_error()));
            }
        }
        check(libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0) as _, "clear ambient")?;
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) as _, "no_new_privs")?;
        let header = CapHeader { version: CAP_VERSION_3, pid: 0 };
        let data = [CapData::default(); 2];
        check(libc::syscall(libc::SYS_capset, &header as *const CapHeader, data.as_ptr()), "capset")?;
    }
    Ok(())
}

/// Descriptors the runtime passed to the hook must not reach the image's ldconfig.
fn close_descriptors() {
    unsafe {
        if libc::syscall(SYS_CLOSE_RANGE, 3u32, u32::MAX, 0u32) != 0 {
            for fd in 3..4096 {
                libc::close(fd);
            }
        }
    }
}
