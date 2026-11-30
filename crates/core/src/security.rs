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
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, MoveFileExW, WriteFile, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE,
        FILE_SHARE_NONE, MOVEFILE_REPLACE_EXISTING,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Returns the string SID of the current process's user account (e.g. `S-1-5-21-...`).
    pub fn current_user_sid() -> Result<String> {
        unsafe {
            let mut token: HANDLE = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                bail!("OpenProcessToken failed: {}", GetLastError());
            }
            let mut needed = 0u32;
            GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed);
            if needed == 0 {
                let err = GetLastError();
                CloseHandle(token);
                bail!("GetTokenInformation size failed: {err}");
            }
            let mut buf = vec![0u8; needed as usize];
            if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), needed, &mut needed) == 0 {
                let err = GetLastError();
                CloseHandle(token);
                bail!("GetTokenInformation failed: {err}");
            }
            CloseHandle(token);
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut sid_ptr: *mut u16 = null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut sid_ptr) == 0 {
                bail!("ConvertSidToStringSidW failed: {}", GetLastError());
            }
            let mut len = 0usize;
            while *sid_ptr.add(len) != 0 {
                len += 1;
            }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid_ptr, len));
            LocalFree(sid_ptr.cast());
            Ok(sid)
        }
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

    /// Atomically writes a file whose protected DACL grants access only to the current user SID.
    /// The file is created with that DACL from the start so there is no window of inherited permissions.
    pub fn write_owner_only_file(path: &Path, content: &[u8]) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let sid = current_user_sid()?;
        // Protected DACL (P): disables inheritance and grants Generic All only to the current user.
        let sd = SecurityDescriptor::from_sddl(&format!("D:P(A;;GA;;;{sid})"))?;
        let mut sa = sd.security_attributes();

        let tmp = path.with_extension(format!("tmp.{}", hex::encode(rand::random::<[u8; 8]>())));
        let w_tmp = wide(&tmp);
        let handle = unsafe {
            CreateFileW(
                w_tmp.as_ptr(),
                FILE_GENERIC_WRITE,
                FILE_SHARE_NONE,
                &mut sa,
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
