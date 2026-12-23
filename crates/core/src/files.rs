//! Browsing, editing and transferring files in containers and volumes, and volume archives.
//! File contents travel as bytes; only the text editor's two routes carry JSON.
use crate::engine::{self, cli, cli_bytes, encode};
use crate::runner::{args, assert_distro_available, hidden, wsl, wsl_bytes, Opts, TreeChild};
use crate::server::{id_param, App};
use crate::state::DISTRO;
use crate::web::{invalid, ok, ApiResult, AppError};
use anyhow::{anyhow, Result};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::BytesMut;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Params = Query<HashMap<String, String>>;

/// The text editor's limit; anything larger is downloaded instead.
const EDIT_LIMIT: usize = 10 * 1024 * 1024;
/// One uploaded or downloaded file is held in memory while it passes through.
const FILE_LIMIT: usize = 100 * 1024 * 1024;
const TRANSFER_SECS: u64 = 300;

/// The volume archive download, opened by the browser itself so it streams to disk.
/// It carries a one-time ticket because a plain download cannot send the token header.
pub const DOWNLOAD_PATH: &str = "/api/volume-download";

pub fn routes() -> Router<Arc<App>> {
    // JSON escaping can grow a text file, so the body may exceed the text limit checked in file_body.
    let edit = DefaultBodyLimit::max(3 * EDIT_LIMIT);
    let file = DefaultBodyLimit::max(FILE_LIMIT);
    Router::new()
        .route("/api/containers/{id}/files", get(container_files).delete(delete_container_file))
        .route("/api/containers/{id}/files/content", get(container_file).put(save_container_file).layer(edit))
        .route("/api/containers/{id}/files/raw", get(download_container_file).put(upload_container_file).layer(file))
        .route("/api/volumes/{id}/files", get(volume_files).delete(delete_volume_file))
        .route("/api/volumes/{id}/files/content", get(volume_file).put(save_volume_file).layer(edit))
        .route("/api/volumes/{id}/files/raw", get(download_volume_file).put(upload_volume_file).layer(file))
        .route("/api/volumes/{id}/export", post(create_download))
        .route(DOWNLOAD_PATH, get(download_volume))
        // The archive is streamed to tar, so its size is not limited here.
        .route("/api/volumes/{id}/import", post(import_volume))
}

// ---------- listing ----------

/// Splits one `ls -la` line into its first `count` fields and the rest, keeping the spaces inside a name.
fn fields(line: &str, count: usize) -> Option<(Vec<&str>, &str)> {
    let mut parts = Vec::with_capacity(count);
    let mut rest = line;
    for _ in 0..count {
        rest = rest.trim_start_matches(' ');
        let (field, tail) = rest.split_once(' ')?;
        parts.push(field);
        rest = tail;
    }
    Some((parts, rest))
}

/// The entries of an `ls -la` listing. `dir_links` names the symlinks that lead to a folder.
fn parse_ls(output: &str, base: &str, dir_links: &[&str]) -> Vec<Value> {
    let mut entries: Vec<Value> = output
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with("total "))
        .filter_map(|line| {
            let mode = line.split(' ').next()?;
            // ls shows a device's "major, minor" where other files show their size.
            let device = usize::from(mode.starts_with(['b', 'c']) && fields(line, 5)?.0[4].ends_with(','));
            let (head, _) = fields(line, 6 + device)?;
            // long-iso dates take two fields, busybox dates three.
            let dated = if head[5 + device].contains('-') { 7 } else { 8 };
            let (head, rest) = fields(line, dated + device)?;
            // busybox pads the year ("Oct  1  2025 name") before the name's own field, never after it.
            let link = mode.starts_with('l');
            let (name, target) = match rest.split_once(" -> ").filter(|_| link) {
                Some((name, target)) => (name, Some(target)),
                None => (rest, None),
            };
            if name.is_empty() || name == "." || name == ".." {
                return None;
            }
            Some(json!({
                "name": name, "path": join_posix(base, name), "mode": mode, "link": target,
                "isDir": mode.starts_with('d') || (link && dir_links.contains(&name)),
                "size": if device == 1 { 0 } else { head[4].parse::<u64>().unwrap_or(0) },
            }))
        })
        .collect();
    entries.sort_by(|a, b| {
        b["isDir"].as_bool().cmp(&a["isDir"].as_bool()).then_with(|| a["name"].as_str().cmp(&b["name"].as_str()))
    });
    entries
}

/// Normalizes a POSIX path the way path.posix.normalize does, keeping it absolute.
fn normalize_posix(raw: &str) -> String {
    let mut parts: Vec<&str> = vec![];
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

fn join_posix(base: &str, name: &str) -> String {
    normalize_posix(&format!("{base}/{name}"))
}

/// A path a request may read, write or delete: normalized, and never the root itself.
fn file_path(raw: &str) -> Result<String> {
    let path = normalize_posix(raw);
    if raw.len() > 4096 || raw.contains('\0') || path == "/" {
        return Err(invalid("파일 경로를 지정해 주세요."));
    }
    Ok(path)
}

fn query_path(q: &HashMap<String, String>) -> &str {
    q.get("path").map_or("", String::as_str)
}

/// Lists a folder, following it when it is a symlink, then after a separator the symlinks that lead to folders.
/// The ls of many busybox images prints "?" for every non-ASCII letter, so without GNU ls the names come from
/// the shell and stat, in the same columns.
const LIST_DIR: &str = "\
ls -la --time-style=long-iso -- \"$1/\" 2>/dev/null || ( cd -- \"$1/\" || exit 1; set --; \
for f in * .*; do if [ -e \"$f\" ] && [ ! -L \"$f\" ]; then set -- \"$@\" \"$f\"; fi; done; \
stat -c '%A 1 0 0 %s - - %n' -- \"$@\" 2>/dev/null || exit 1; \
for f in * .*; do if [ -L \"$f\" ]; then printf 'lrwxrwxrwx 1 0 0 0 - - %s -> %s\\n' \"$f\" \"$(readlink -- \"$f\")\"; fi; done \
) || ls -la -- \"$1/\" || exit 1; \
printf '\\037\\n'; cd -- \"$1/\" 2>/dev/null || exit 0; \
for f in * .*; do if [ -L \"$f\" ] && [ -d \"$f\" ]; then printf '%s\\n' \"$f\"; fi; done; exit 0";

async fn container_files(Path(id): Path<String>, Query(q): Params) -> ApiResult {
    let id = id_param(&id)?;
    let path = normalize_posix(query_path(&q));
    let output = cli(&args(["exec", &id, "sh", "-c", LIST_DIR, "sh", &path]), Opts::timeout(15)).await?;
    let (listing, links) = output.split_once('\u{1f}').unwrap_or((&output, ""));
    let links: Vec<&str> = links.lines().filter(|l| !l.is_empty()).collect();
    Ok(Json(json!({ "path": path, "entries": parse_ls(listing, &path, &links) })))
}

// ---------- contents ----------

/// A file as editable text. Showing other bytes in the editor and saving them would destroy the file.
fn editable(path: &str, bytes: Vec<u8>) -> ApiResult {
    match String::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => Ok(Json(json!({ "path": path, "text": text }))),
        _ => Err(invalid("UTF-8 텍스트 파일이 아니어서 편집할 수 없습니다. 다운로드해 주세요.").into()),
    }
}

fn file_body(body: &Value) -> Result<(String, String)> {
    let ok_keys = body.as_object().is_some_and(|o| o.keys().all(|k| k == "path" || k == "text"));
    match (body["path"].as_str(), body["text"].as_str()) {
        (Some(p), Some(t)) if ok_keys && t.len() <= EDIT_LIMIT => Ok((file_path(p)?, t.to_string())),
        _ => Err(invalid("파일 저장 요청을 확인해 주세요.")),
    }
}

fn transfer(max_bytes: usize) -> Opts {
    Opts { max_bytes, ..Opts::timeout(TRANSFER_SECS) }
}

fn attachment(bytes: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/octet-stream")], bytes).into_response()
}

async fn read_container(id: &str, path: &str, limit: usize) -> Result<Vec<u8>> {
    cli_bytes(&args(["exec", &id_param(id)?, "cat", "--", path]), transfer(limit)).await
}

async fn write_container(id: &str, path: &str, contents: Vec<u8>) -> ApiResult {
    let id = id_param(id)?;
    cli(&args(["exec", "-i", &id, "sh", "-c", "cat > \"$1\"", "sh", path]), transfer(EDIT_LIMIT).input(contents)).await?;
    Ok(Json(json!({ "ok": true, "path": path })))
}

async fn container_file(Path(id): Path<String>, Query(q): Params) -> ApiResult {
    let path = file_path(query_path(&q))?;
    editable(&path, read_container(&id, &path, EDIT_LIMIT).await?)
}

async fn save_container_file(Path(id): Path<String>, Json(body): Json<Value>) -> ApiResult {
    let (path, text) = file_body(&body)?;
    write_container(&id, &path, text.into_bytes()).await
}

async fn download_container_file(Path(id): Path<String>, Query(q): Params) -> Result<Response, AppError> {
    Ok(attachment(read_container(&id, &file_path(query_path(&q))?, FILE_LIMIT).await?))
}

async fn upload_container_file(Path(id): Path<String>, Query(q): Params, body: Bytes) -> ApiResult {
    write_container(&id, &file_path(query_path(&q))?, body.into()).await
}

async fn delete_container_file(Path(id): Path<String>, Query(q): Params) -> ApiResult {
    let id = id_param(&id)?;
    cli(&args(["exec", &id, "rm", "-rf", "--", &file_path(query_path(&q))?]), Opts::timeout(60)).await?;
    ok()
}

// ---------- volumes ----------

/// The volume's folder inside the engine; paths below it go through [`VOL_NO_SYMLINK_PREFIX`].
async fn mountpoint(id: &str) -> Result<String> {
    let vol = engine::inspect("volumes", &id_param(id)?).await?;
    // nerdctl answers with a one-element array.
    let vol = vol.get(0).unwrap_or(&vol);
    let path = vol["Mountpoint"].as_str().filter(|m| !m.is_empty()).ok_or_else(|| anyhow!("볼륨 마운트 경로를 찾을 수 없습니다."))?;
    Ok(path.trim_end_matches('/').to_string())
}

/// Shell helper that walks every component of `$2` under `$1` and fails closed if any parent is a symlink,
/// so a container cannot point Naru, which runs as root in the distribution, outside its volume.
const VOL_NO_SYMLINK_PREFIX: &str = "\
mp=\"$1\"; rel=\"$2\"; \
cur=\"$mp\"; \
old_ifs=\"$IFS\"; IFS=/; set -f; \
for seg in $rel; do \
  [ -z \"$seg\" ] && continue; \
  [ -L \"$cur\" ] && { echo 'symlink component not allowed' >&2; exit 1; }; \
  cur=\"$cur/$seg\"; \
done; \
IFS=\"$old_ifs\"; set +f; ";
const NO_LEAF_SYMLINK: &str = "[ -L \"$cur\" ] && { echo 'symlink not allowed' >&2; exit 1; }; ";

async fn volume_command(id: &str, path: &str, action: &str) -> Result<Vec<String>> {
    let script = format!("{VOL_NO_SYMLINK_PREFIX}{action}");
    Ok(args(["sh", "-c", &script, "sh", &mountpoint(id).await?, path]))
}

async fn volume_files(Path(id): Path<String>, Query(q): Params) -> ApiResult {
    let path = normalize_posix(query_path(&q));
    let list = format!("{NO_LEAF_SYMLINK}[ -d \"$cur\" ] || {{ echo 'folder not found' >&2; exit 1; }}; ls -la -- \"$cur/\" 2>/dev/null || true");
    let output = wsl(&volume_command(&id, &path, &list).await?, Opts::timeout(15)).await?;
    Ok(Json(json!({ "path": path, "entries": parse_ls(&output, &path, &[]) })))
}

async fn read_volume(id: &str, path: &str, limit: usize) -> Result<Vec<u8>> {
    let read = format!("{NO_LEAF_SYMLINK}cat -- \"$cur\"");
    wsl_bytes(&volume_command(id, path, &read).await?, transfer(limit)).await
}

async fn write_volume(id: &str, path: &str, contents: Vec<u8>) -> ApiResult {
    let write = format!("{NO_LEAF_SYMLINK}cat > \"$cur\"");
    wsl(&volume_command(id, path, &write).await?, transfer(EDIT_LIMIT).input(contents)).await?;
    Ok(Json(json!({ "ok": true, "path": path })))
}

async fn volume_file(Path(id): Path<String>, Query(q): Params) -> ApiResult {
    let path = file_path(query_path(&q))?;
    editable(&path, read_volume(&id, &path, EDIT_LIMIT).await?)
}

async fn save_volume_file(Path(id): Path<String>, Json(body): Json<Value>) -> ApiResult {
    let (path, text) = file_body(&body)?;
    write_volume(&id, &path, text.into_bytes()).await
}

async fn download_volume_file(Path(id): Path<String>, Query(q): Params) -> Result<Response, AppError> {
    Ok(attachment(read_volume(&id, &file_path(query_path(&q))?, FILE_LIMIT).await?))
}

async fn upload_volume_file(Path(id): Path<String>, Query(q): Params, body: Bytes) -> ApiResult {
    write_volume(&id, &file_path(query_path(&q))?, body.into()).await
}

async fn delete_volume_file(Path(id): Path<String>, Query(q): Params) -> ApiResult {
    // Reject any symlinked parent directory; if the leaf itself is a symlink, unlink only the symlink.
    let remove = "if [ -L \"$cur\" ]; then rm -f -- \"$cur\"; else rm -rf -- \"$cur\"; fi";
    wsl(&volume_command(&id, &file_path(query_path(&q))?, remove).await?, Opts::timeout(60)).await?;
    ok()
}

// ---------- volume archives ----------

fn tar_child(extra: &[&str]) -> Result<TreeChild> {
    assert_distro_available()?;
    let mut a = args(["--distribution", DISTRO, "--user", "root", "--exec", "tar"]);
    a.extend(extra.iter().map(|s| s.to_string()));
    let spawned = hidden("wsl.exe").args(a).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    Ok(TreeChild::new(spawned, Duration::from_millis(500)))
}

/// Keeps reading tar's messages so it never blocks on them, and returns the last few lines.
fn collect_errors(child: &mut TreeChild) -> tokio::task::JoinHandle<String> {
    let stderr = child.take_stderr();
    tokio::spawn(async move {
        let mut tail: Vec<u8> = vec![];
        let mut buf = [0u8; 4096];
        if let Some(mut stderr) = stderr {
            while let Ok(n @ 1..) = stderr.read(&mut buf).await {
                tail.extend_from_slice(&buf[..n]);
                tail.drain(..tail.len().saturating_sub(4096));
            }
        }
        let text = String::from_utf8_lossy(&tail).into_owned();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        lines[lines.len().saturating_sub(3)..].join("\n")
    })
}

struct Download {
    volume: String,
    expires: Instant,
}

static DOWNLOADS: LazyLock<Mutex<HashMap<String, Download>>> = LazyLock::new(Default::default);

/// Issues a download address valid once, for 30 seconds. Checking the volume here lets the screen show an
/// error, which a failed browser download would not.
async fn create_download(Path(id): Path<String>) -> ApiResult {
    mountpoint(&id).await?;
    let ticket = hex::encode(rand::random::<[u8; 24]>());
    let mut downloads = DOWNLOADS.lock().unwrap();
    downloads.retain(|_, d| d.expires > Instant::now());
    downloads.insert(ticket.clone(), Download { volume: id, expires: Instant::now() + Duration::from_secs(30) });
    Ok(Json(json!({ "url": format!("{DOWNLOAD_PATH}?ticket={ticket}") })))
}

fn redeem(ticket: &str) -> Option<String> {
    DOWNLOADS.lock().unwrap().remove(ticket).filter(|d| d.expires > Instant::now()).map(|d| d.volume)
}

async fn download_volume(Query(q): Params) -> Result<Response, AppError> {
    let Some(id) = q.get("ticket").and_then(|t| redeem(t)) else {
        return Ok((StatusCode::FORBIDDEN, Json(json!({ "error": "다운로드 주소가 만료되었습니다. 다시 시도해 주세요." }))).into_response());
    };
    // Numeric owners: the distribution's user names have nothing to do with the container's.
    let mut child = tar_child(&["-czf", "-", "--numeric-owner", "-C", &mountpoint(&id).await?, "."])?;
    let stdout = child.take_stdout().ok_or_else(|| anyhow!("볼륨 내보내기 stdout 파이프를 열 수 없습니다."))?;
    let errors = collect_errors(&mut child);
    // The child lives as long as the download; dropping the stream reaps the WSL tree. A tar that failed ends
    // the download with an error, so the browser does not keep a truncated backup as a good one.
    let stream = futures_util::stream::try_unfold(Some((child, stdout, errors)), |state| async move {
        let Some((mut child, mut stdout, errors)) = state else { return Ok(None) };
        let mut buf = BytesMut::with_capacity(64 * 1024);
        if stdout.read_buf(&mut buf).await? > 0 {
            return Ok(Some((buf.freeze(), Some((child, stdout, errors)))));
        }
        if child.wait().await?.success() {
            return Ok(None);
        }
        let reason = errors.await.unwrap_or_default();
        eprintln!("볼륨 백업 실패: {reason}");
        Err(std::io::Error::other(reason))
    });
    let name = format!("attachment; filename=\"{}.tar.gz\"", encode(&id));
    Ok(([(header::CONTENT_TYPE, "application/gzip".to_string()), (header::CONTENT_DISPOSITION, name)], Body::from_stream(stream)).into_response())
}

async fn import_volume(Path(id): Path<String>, body: Body) -> ApiResult {
    let mountpoint = mountpoint(&id).await?;
    // Refuse import if any pre-existing symlink inside the volume exists so tar cannot write through it as WSL root.
    let symlinks = wsl(&args(["sh", "-c", "find \"$1\" -type l -print -quit", "sh", &mountpoint]), Opts::timeout(120)).await?;
    if !symlinks.is_empty() {
        return Err(invalid("볼륨 내부에 심볼릭 링크가 있어 안전하게 복원할 수 없습니다.").into());
    }
    let mut upload = body.into_data_stream();
    let mut head = BytesMut::new();
    while head.len() < 2 {
        let Some(chunk) = upload.next().await else { break };
        head.extend_from_slice(&chunk?);
    }
    if head.is_empty() {
        return Err(invalid("빈 아카이브입니다. 파일을 확인해 주세요.").into());
    }
    // The file dialog offers plain .tar files too.
    let extract = if head.starts_with(&[0x1f, 0x8b]) { "-xzf" } else { "-xf" };
    // Owners are restored: a database refuses to start on files that all became root's.
    let mut child = tar_child(&[extract, "-", "--numeric-owner", "-C", &mountpoint])?;
    let errors = collect_errors(&mut child);
    let mut stdin = child.take_stdin().ok_or_else(|| anyhow!("볼륨 복원 stdin 파이프를 열 수 없습니다."))?;
    let mut accepting = stdin.write_all(&head).await.is_ok();
    while let Some(chunk) = upload.next().await {
        let Ok(chunk) = chunk else {
            child.kill_and_wait().await;
            return Err(anyhow!("업로드가 중간에 끊겨 일부만 복원되었습니다. 다시 복원해 주세요.").into());
        };
        // Once tar has given up, the rest is only read so the browser finishes sending and gets the reason.
        accepting = accepting && stdin.write_all(&chunk).await.is_ok();
    }
    let _ = stdin.shutdown().await;
    drop(stdin);
    if !child.wait().await?.success() {
        return Err(anyhow!("볼륨을 복원하지 못했습니다: {}", errors.await.unwrap_or_default()).into());
    }
    ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listings_parse_long_iso_and_busybox_formats() {
        let out = "total 8\n\
            drwxr-xr-x 2 root root 4096 2026-10-01 10:00 conf d\n\
            -rw-r--r-- 1 root root 12 2026-10-01 10:00 a.txt\n\
            -rw-r--r--    1 root     root            5 Oct  1 10:00 b.txt\n\
            drwxr-xr-x 2 root root 4096 2026-10-01 10:00 .\n";
        let entries = parse_ls(out, "/etc", &[]);
        let names: Vec<_> = entries.iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["conf d", "a.txt", "b.txt"]);
        assert_eq!(entries[0]["path"], "/etc/conf d");
        assert_eq!(entries[1]["size"], 12);
    }

    #[test]
    fn posix_paths_never_climb_above_root() {
        assert_eq!(normalize_posix("../../etc/passwd"), "/etc/passwd");
        assert_eq!(normalize_posix("/a/./b/../c/"), "/a/c");
        assert_eq!(normalize_posix(""), "/");
    }

    #[test]
    fn listings_keep_spaces_links_and_devices() {
        let out = "total 8\ndrwxr-xr-x    2 root     root          4096 Oct 29 22:46 my dir\n\
                   -rw-r--r-- 1 root root 12 2026-01-10 15:38 a  b.txt\n\
                   -rw-r--r-- 1 root root 3 2026-01-10 15:38 x -> y\n\
                   lrwxrwxrwx 1 root root 7 2026-01-10 15:38 bin -> usr/bin\n\
                   lrwxrwxrwx    1 root     root             9 Oct 29  2025 file link -> /etc/host\n\
                   crw-rw-rw- 1 root root 1, 3 2026-01-10 15:38 null\n\
                   crw-rw-rw- 1 0 0 0 - - 한글 장치\n";
        let rows = parse_ls(out, "/", &["bin"]);
        let row = |name: &str| rows.iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("{name}: {rows:?}"));
        assert_eq!(row("my dir")["isDir"], true);
        assert_eq!(row("a  b.txt")["size"], 12);
        assert_eq!(row("x -> y")["link"], Value::Null);
        assert_eq!((&row("bin")["isDir"], &row("bin")["link"], &row("bin")["path"]), (&json!(true), &json!("usr/bin"), &json!("/bin")));
        assert_eq!((&row("file link")["isDir"], &row("file link")["link"]), (&json!(false), &json!("/etc/host")));
        assert_eq!(row("null")["mode"], "crw-rw-rw-");
        assert_eq!(row("한글 장치")["size"], 0);
    }

    #[test]
    fn only_whole_utf8_text_is_editable() {
        assert!(editable("/a", "한글\n".into()).is_ok());
        assert!(editable("/a", vec![0x89, b'P', b'N', b'G']).is_err());
        assert!(editable("/a", vec![b'a', 0, b'b']).is_err());
    }

    #[test]
    fn a_download_ticket_works_once_and_expires() {
        let add = |ticket: &str, expires: Instant| {
            DOWNLOADS.lock().unwrap().insert(ticket.into(), Download { volume: "data".into(), expires });
        };
        add("good", Instant::now() + Duration::from_secs(30));
        assert_eq!(redeem("good").as_deref(), Some("data"));
        assert_eq!(redeem("good"), None);
        add("late", Instant::now());
        assert_eq!(redeem("late"), None);
        assert_eq!(redeem("unknown"), None);
    }

    #[test]
    fn the_root_is_never_a_file_target() {
        for bad in ["", "/", "/..", "/a/..", "/a\0"] {
            assert!(file_path(bad).is_err(), "{bad:?}");
        }
        assert_eq!(file_path("/a/../b c").unwrap(), "/b c");
    }
}
