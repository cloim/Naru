//! Request admission: Host and Origin checks, the session token and the optional Tailscale remote access.
use regex::Regex;
use serde::Deserialize;
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::Path;
use std::sync::LazyLock;

#[derive(Debug, Clone)]
pub struct Remote {
    pub host: String,
    pub users: HashSet<String>,
}

#[derive(Deserialize)]
struct RawRemote {
    #[serde(default)]
    host: serde_json::Value,
    #[serde(default)]
    users: serde_json::Value,
}

/// Remote access is off unless remote.json names the Tailscale serve host and the tailnet logins allowed to use it.
pub fn load_remote(file: &Path) -> Option<Remote> {
    let raw: RawRemote = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    let users: Vec<String> = raw
        .users
        .as_array()
        .map(|list| list.iter().map(|u| u.as_str().map(String::from).unwrap_or_else(|| u.to_string())).collect())
        .unwrap_or_default();
    parse_remote(raw.host.as_str().unwrap_or(""), &users)
}

/// A usable remote setting: a Tailscale serve host and at least one allowed tailnet login.
pub fn parse_remote(host: &str, users: &[String]) -> Option<Remote> {
    static HOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9.-]+\.ts\.net(:\d{1,5})?$").unwrap());
    let host = host.trim().to_lowercase();
    let users: HashSet<String> = users.iter().map(|u| u.trim().to_lowercase()).filter(|u| !u.is_empty()).collect();
    (HOST.is_match(&host) && !users.is_empty()).then_some(Remote { host, users })
}

pub struct Request<'a> {
    pub host: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub tailscale_user: Option<&'a str>,
    pub peer: Option<IpAddr>,
}

/// Returns the page scheme for an allowed request, or None. Remote requests must arrive through `tailscale serve`,
/// which connects from loopback and replaces any client-supplied Tailscale-User-Login with the verified tailnet login.
pub fn access(req: &Request, port: u16, remote: Option<&Remote>) -> Option<&'static str> {
    let local_hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if let Some(host) = req.host {
        if local_hosts.iter().any(|h| h == host) {
            let origins = [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}")];
            return match req.origin {
                None => Some("http"),
                Some(origin) if origins.iter().any(|o| o == origin) => Some("http"),
                _ => None,
            };
        }
    }
    let remote = remote?;
    let loopback = req.peer.is_some_and(|ip| match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    });
    let host_ok = req.host.is_some_and(|h| h.to_lowercase() == remote.host);
    let user_ok = remote.users.contains(&req.tailscale_user.unwrap_or("").to_lowercase());
    let origin_ok = req.origin.is_none_or(|o| o.to_lowercase() == format!("https://{}", remote.host));
    (host_ok && loopback && user_ok && origin_ok).then_some("https")
}

/// Constant-time comparison so the token cannot be guessed byte by byte from timing.
pub fn token_matches(supplied: &str, expected: &str) -> bool {
    let (a, b) = (supplied.as_bytes(), expected.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(windows)]
pub mod winacl {
    use anyhow::{anyhow, bail, Result};
    use std::ffi::OsStr;
    use std::net::{IpAddr, SocketAddr};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCP6TABLE_OWNER_PID, MIB_TCPROW_OWNER_PID,
        MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetNamedSecurityInfoW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        GetSecurityDescriptorDacl, GetTokenInformation, TokenUser, ACL,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, MoveFileExW, WriteFile, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE,
        FILE_SHARE_NONE, MOVEFILE_REPLACE_EXISTING,
    };
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::RemoteDesktop::{
        WTSEnumerateProcessesW, WTSFreeMemory, WTS_CURRENT_SERVER_HANDLE, WTS_PROCESS_INFOW,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe fn sid_to_string(sid: PSID) -> Result<String> {
        let mut sid_ptr: *mut u16 = null_mut();
        if ConvertSidToStringSidW(sid, &mut sid_ptr) == 0 {
            bail!("ConvertSidToStringSidW failed: {}", GetLastError());
        }
        let mut len = 0usize;
        while *sid_ptr.add(len) != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(sid_ptr, len));
        LocalFree(sid_ptr.cast());
        Ok(s)
    }

    unsafe fn token_user_sid(token: HANDLE) -> Result<String> {
        let mut needed = 0u32;
        GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed);
        if needed == 0 {
            bail!("GetTokenInformation size failed: {}", GetLastError());
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; words];
        if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), needed, &mut needed) == 0 {
            bail!("GetTokenInformation failed: {}", GetLastError());
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        sid_to_string(user.User.Sid)
    }

    /// Returns the string SID of the current process's user account (e.g. `S-1-5-21-...`).
    pub fn current_user_sid() -> Result<String> {
        unsafe {
            let mut token: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                bail!("OpenProcessToken failed: {}", GetLastError());
            }
            let res = token_user_sid(token);
            CloseHandle(token);
            res
        }
    }

    fn is_trusted_sid(sid: &str, current: &str) -> bool {
        sid == current || sid == "S-1-5-18" || sid == "S-1-5-32-544"
    }

    /// RAII wrapper around a Win32 SECURITY_DESCRIPTOR allocated from SDDL.
    pub struct SecurityDescriptor {
        ptr: PSECURITY_DESCRIPTOR,
    }

    impl SecurityDescriptor {
        pub fn from_sddl(sddl: &str) -> Result<Self> {
            let w = wide(sddl);
            let mut ptr: PSECURITY_DESCRIPTOR = null_mut();
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut ptr,
                    null_mut(),
                )
            };
            if ok == 0 || ptr.is_null() {
                bail!("ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}", unsafe {
                    GetLastError()
                });
            }
            Ok(Self { ptr })
        }

        pub fn security_attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.ptr,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for SecurityDescriptor {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe { LocalFree(self.ptr) };
            }
        }
    }

    /// Applies a protected (non-inheriting) DACL to a directory granting Full Control only to
    /// the current user SID, Administrators, and SYSTEM, with object/container inheritance for children.
    pub fn harden_owner_only_dir(path: &Path) -> Result<()> {
        let sid = current_user_sid()?;
        let sd = SecurityDescriptor::from_sddl(&format!(
            "D:P(A;OICI;GA;;;{sid})(A;OICI;GA;;;BA)(A;OICI;GA;;;SY)"
        ))?;
        let mut dacl_present = 0i32;
        let mut dacl: *mut ACL = null_mut();
        let mut dacl_defaulted = 0i32;
        let ok = unsafe {
            GetSecurityDescriptorDacl(sd.ptr, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
        };
        if ok == 0 || dacl_present == 0 || dacl.is_null() {
            bail!("GetSecurityDescriptorDacl failed: {}", unsafe { GetLastError() });
        }
        let mut w_path = wide(path);
        let rc = unsafe {
            SetNamedSecurityInfoW(
                w_path.as_mut_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                dacl,
                null_mut(),
            )
        };
        if rc != ERROR_SUCCESS {
            bail!("SetNamedSecurityInfoW failed for {}: Win32 error {rc}", path.display());
        }
        Ok(())
    }

    /// Verifies that `path` is owned by the current user, Administrators, or SYSTEM.
    pub fn verify_path_owner_is_trusted(path: &Path) -> Result<()> {
        let current = current_user_sid()?;
        let w_path = wide(path);
        let mut owner: PSID = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let rc = unsafe {
            GetNamedSecurityInfoW(
                w_path.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            )
        };
        if rc != ERROR_SUCCESS {
            bail!("GetNamedSecurityInfoW failed for {}: Win32 error {rc}", path.display());
        }
        let owner_sid = unsafe { sid_to_string(owner) };
        if !sd.is_null() {
            unsafe { LocalFree(sd) };
        }
        let owner_sid = owner_sid?;
        if !is_trusted_sid(&owner_sid, &current) {
            bail!("신뢰할 수 없는 소유자({})의 경로입니다: {}", owner_sid, path.display());
        }
        Ok(())
    }

    /// Verifies that the server process hosting the open `pipe` belongs to the current user,
    /// Administrators, or SYSTEM.
    pub fn verify_pipe_server_is_trusted(pipe: &std::fs::File) -> Result<()> {
        use std::os::windows::io::AsRawHandle;
        let pipe_handle = pipe.as_raw_handle() as HANDLE;
        let current = current_user_sid()?;
        let mut pid = 0u32;
        // SAFETY: `pipe` is borrowed, so its handle stays open for the call; `pid` is a valid out pointer.
        if unsafe { GetNamedPipeServerProcessId(pipe_handle, &mut pid) } == 0 || pid == 0 {
            bail!("GetNamedPipeServerProcessId failed: {}", unsafe { GetLastError() });
        }
        let proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if proc.is_null() {
            bail!("OpenProcess(pid={pid}) failed: {}", unsafe { GetLastError() });
        }
        let mut token: HANDLE = null_mut();
        let ok = unsafe { OpenProcessToken(proc, TOKEN_QUERY, &mut token) };
        unsafe { CloseHandle(proc) };
        if ok == 0 {
            bail!("OpenProcessToken(pid={pid}) failed: {}", unsafe { GetLastError() });
        }
        let server_sid = unsafe { token_user_sid(token) };
        unsafe { CloseHandle(token) };
        let server_sid = server_sid?;
        if !is_trusted_sid(&server_sid, &current) {
            bail!("신뢰할 수 없는 파이프 서버 소유자({server_sid}, pid={pid})입니다.");
        }
        Ok(())
    }

    /// Session ID and image name of a process. Enumerates instead of opening the process: a standard user gets
    /// ERROR_ACCESS_DENIED from ProcessIdToSessionId for SYSTEM services such as tailscaled.
    fn process_session_and_name(target_pid: u32) -> Option<(u32, String)> {
        let mut list: *mut WTS_PROCESS_INFOW = null_mut();
        let mut count = 0u32;
        // SAFETY: both out pointers are valid for the call; reserved is 0 and version is 1 as documented.
        if unsafe { WTSEnumerateProcessesW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut list, &mut count) } == 0 || list.is_null() {
            return None;
        }
        // SAFETY: on success `list` points to `count` initialized entries until WTSFreeMemory below.
        let entries = unsafe { std::slice::from_raw_parts(list, count as usize) };
        let found = entries.iter().find(|p| p.ProcessId == target_pid && !p.pProcessName.is_null()).map(|p| {
            // SAFETY: pProcessName is a NUL-terminated string in the same allocation, still live here.
            let name = unsafe {
                let len = (0..).take_while(|&i| *p.pProcessName.add(i) != 0).count();
                String::from_utf16_lossy(std::slice::from_raw_parts(p.pProcessName, len))
            };
            (p.SessionId, name)
        });
        // SAFETY: `list` was allocated by WTSEnumerateProcessesW and is not used afterwards.
        unsafe { WTSFreeMemory(list.cast()) };
        found
    }

    fn tcp_client_pid(peer: SocketAddr, local_port: u16) -> Option<u32> {
        let peer_port_net = (peer.port().to_be() as u32) & 0xffff;
        let local_port_net = (local_port.to_be() as u32) & 0xffff;
        match peer.ip().to_canonical() {
            IpAddr::V4(v4) => {
                let peer_ip = u32::from_ne_bytes(v4.octets());
                let mut size = 0u32;
                let rc = unsafe {
                    GetExtendedTcpTable(null_mut(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_ALL, 0)
                };
                if rc != ERROR_INSUFFICIENT_BUFFER || size == 0 {
                    return None;
                }
                let words = (size as usize).div_ceil(std::mem::size_of::<usize>());
                let mut buf = vec![0usize; words];
                let rc = unsafe {
                    GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET as u32, TCP_TABLE_OWNER_PID_ALL, 0)
                };
                if rc != ERROR_SUCCESS {
                    return None;
                }
                let table = unsafe { &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID) };
                let count = table.dwNumEntries as usize;
                let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), count) };
                rows.iter().find_map(|r: &MIB_TCPROW_OWNER_PID| {
                    ((r.dwLocalAddr == peer_ip)
                        && ((r.dwLocalPort & 0xffff) == peer_port_net)
                        && ((r.dwRemotePort & 0xffff) == local_port_net))
                        .then_some(r.dwOwningPid)
                })
            }
            IpAddr::V6(v6) => {
                let peer_ip = v6.octets();
                let mut size = 0u32;
                let rc = unsafe {
                    GetExtendedTcpTable(null_mut(), &mut size, 0, AF_INET6 as u32, TCP_TABLE_OWNER_PID_ALL, 0)
                };
                if rc != ERROR_INSUFFICIENT_BUFFER || size == 0 {
                    return None;
                }
                let words = (size as usize).div_ceil(std::mem::size_of::<usize>());
                let mut buf = vec![0usize; words];
                let rc = unsafe {
                    GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET6 as u32, TCP_TABLE_OWNER_PID_ALL, 0)
                };
                if rc != ERROR_SUCCESS {
                    return None;
                }
                let table = unsafe { &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID) };
                let count = table.dwNumEntries as usize;
                let rows = unsafe { std::slice::from_raw_parts(table.table.as_ptr(), count) };
                rows.iter().find_map(|r: &MIB_TCP6ROW_OWNER_PID| {
                    ((r.ucLocalAddr == peer_ip)
                        && ((r.dwLocalPort & 0xffff) == peer_port_net)
                        && ((r.dwRemotePort & 0xffff) == local_port_net))
                        .then_some(r.dwOwningPid)
                })
            }
        }
    }

    /// Returns true only when the loopback TCP peer belongs to a Session 0 `tailscaled.exe` service process.
    /// Prevents interactive local Windows users from spoofing `Host` + `Tailscale-User-Login` against `/api/session`.
    pub fn is_loopback_peer_tailscaled(peer: SocketAddr, local_port: u16) -> bool {
        let Some(pid) = tcp_client_pid(peer, local_port) else {
            return false;
        };
        process_session_and_name(pid)
            .is_some_and(|(session, name)| session == 0 && name.eq_ignore_ascii_case("tailscaled.exe"))
    }

    /// Atomically writes a file whose protected DACL grants access only to the current user SID.
    /// The file is created with that DACL from the start so there is no window of inherited permissions.
    pub fn write_owner_only_file(path: &Path, content: &[u8]) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let sid = current_user_sid()?;
        // Protected DACL (P): disables inheritance and grants Generic All only to the current user.
        let sd = SecurityDescriptor::from_sddl(&format!("D:P(A;;GA;;;{sid})"))?;
        let sa = sd.security_attributes();

        let tmp = path.with_extension(format!("tmp.{}", hex::encode(rand::random::<[u8; 8]>())));
        let w_tmp = wide(&tmp);
        let handle = unsafe {
            CreateFileW(
                w_tmp.as_ptr(),
                FILE_GENERIC_WRITE,
                FILE_SHARE_NONE,
                &sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(anyhow!("CreateFileW failed for {}: {}", tmp.display(), unsafe { GetLastError() }));
        }
        let mut written = 0u32;
        let ok = unsafe {
            WriteFile(
                handle,
                content.as_ptr(),
                content.len().min(u32::MAX as usize) as u32,
                &mut written,
                null_mut(),
            )
        };
        let write_err = if ok == 0 { Some(unsafe { GetLastError() }) } else { None };
        unsafe { CloseHandle(handle) };
        if let Some(err) = write_err {
            let _ = std::fs::remove_file(&tmp);
            bail!("WriteFile failed: {err}");
        }
        if written as usize != content.len() {
            let _ = std::fs::remove_file(&tmp);
            bail!("short write to {}", tmp.display());
        }
        let w_dst = wide(path);
        let moved = unsafe { MoveFileExW(w_tmp.as_ptr(), w_dst.as_ptr(), MOVEFILE_REPLACE_EXISTING) };
        if moved == 0 {
            let err = unsafe { GetLastError() };
            let _ = std::fs::remove_file(&tmp);
            bail!("MoveFileExW failed: {err}");
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn system_process_session_is_readable_without_elevation() {
            // PID 4 is always the SYSTEM-owned "System" process, which a standard user cannot open.
            assert_eq!(process_session_and_name(4), Some((0, "System".into())));
            assert_eq!(process_session_and_name(u32::MAX), None);
        }

        #[test]
        fn ordinary_loopback_client_is_not_tailscaled() {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let _client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let (_server, peer) = listener.accept().unwrap();
            assert_eq!(tcp_client_pid(peer, port), Some(std::process::id()));
            assert!(!is_loopback_peer_tailscaled(peer, port));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req<'a>(host: &'a str, origin: Option<&'a str>) -> Request<'a> {
        Request { host: Some(host), origin, tailscale_user: None, peer: Some("127.0.0.1".parse().unwrap()) }
    }

    #[test]
    fn local_requests_need_matching_host_and_origin() {
        assert_eq!(access(&req("127.0.0.1:49170", None), 49170, None), Some("http"));
        assert_eq!(access(&req("localhost:49170", Some("http://localhost:49170")), 49170, None), Some("http"));
        assert_eq!(access(&req("localhost:49170", Some("http://evil.example")), 49170, None), None);
        assert_eq!(access(&req("evil.example", None), 49170, None), None);
    }

    #[test]
    fn remote_requests_need_loopback_host_user_and_origin() {
        let remote = Remote { host: "pc.tail.ts.net:8461".into(), users: ["me@example.com".into()].into() };
        let mut r = req("pc.tail.ts.net:8461", Some("https://pc.tail.ts.net:8461"));
        r.tailscale_user = Some("Me@Example.com");
        assert_eq!(access(&r, 49170, Some(&remote)), Some("https"));
        r.peer = Some("100.64.0.2".parse().unwrap());
        assert_eq!(access(&r, 49170, Some(&remote)), None);
        r.peer = Some("127.0.0.1".parse().unwrap());
        r.tailscale_user = Some("other@example.com");
        assert_eq!(access(&r, 49170, Some(&remote)), None);
    }

    #[test]
    fn remote_setting_needs_tailnet_host_and_users() {
        let remote = parse_remote(" PC.Tail.ts.net:8461 ", &[" Me@Example.com ".into(), "".into()]).unwrap();
        assert_eq!(remote.host, "pc.tail.ts.net:8461");
        assert!(remote.users.contains("me@example.com") && remote.users.len() == 1);
        assert!(parse_remote("pc.example.com", &["me@example.com".into()]).is_none());
        assert!(parse_remote("pc.tail.ts.net", &[" ".into()]).is_none());
    }

    #[test]
    fn token_comparison() {
        assert!(token_matches("abc", "abc"));
        assert!(!token_matches("abd", "abc"));
        assert!(!token_matches("ab", "abc"));
    }
}
