//! Ensure desktop windows share a local MCP listener.
use super::{
    configured_port, configured_token, CLIENT_ACTIVITY_HEADER, IDENTITY_HEADER, REGISTER_PATH,
};
use crate::{config, git};
use axum::http::HeaderValue;
use serde::Serialize;
use serde_json::Value;
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn has_flag(headers: &str, flag: &str) -> bool {
    headers.lines().any(|line| {
        line.split_once(':')
            .is_some_and(|(name, value)| name.eq_ignore_ascii_case(flag) && value.trim() == "1")
    })
}

fn probe(
    addr: SocketAddr,
    before_launch: bool,
    token: Option<&HeaderValue>,
) -> Result<StatusState, String> {
    probe_checkout(addr, before_launch, token, None).map(|(state, _)| state)
}

fn probe_checkout(
    addr: SocketAddr,
    before_launch: bool,
    token: Option<&HeaderValue>,
    checkout: Option<&str>,
) -> Result<(StatusState, Option<String>), String> {
    // Release this reservation before spawning. Never bind while the child is
    // starting, because it must be able to claim the listener itself.
    if before_launch && TcpListener::bind(addr).is_ok() {
        return Ok((StatusState::Stopped, None));
    }
    let timeout = Duration::from_millis(350);
    let connect_timeout = if before_launch {
        timeout
    } else {
        Duration::from_millis(25)
    };
    let stream = match TcpStream::connect_timeout(&addr, connect_timeout) {
        Ok(stream) => stream,
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            return Ok((StatusState::Stopped, None))
        }
        // Winsock can time out connecting to a free loopback port. Confirm
        // availability before launching, and let the child bind during startup.
        Err(error)
            if error.kind() == io::ErrorKind::TimedOut
                && (!before_launch || TcpListener::bind(addr).is_ok()) =>
        {
            return Ok((StatusState::Stopped, None))
        }
        Err(error) => return Err(format!("Could not check MCP at {addr}: {error}")),
    };
    let request = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-11-25", "branchlineCheckoutPath": checkout}
    });
    let occupied = || {
        format!(
            "Port {} is in use. Choose another Branchline MCP port.",
            addr.port()
        )
    };
    let response = exchange(
        stream,
        addr,
        "/mcp",
        &desktop_headers(token)?,
        &request.to_string(),
        timeout,
    )
    .map_err(|_| occupied())?;
    let response = std::str::from_utf8(&response).map_err(|_| occupied())?;
    let (headers, body) = response.split_once("\r\n\r\n").ok_or_else(occupied)?;
    if headers.starts_with("HTTP/1.1 401 ") && has_flag(headers, IDENTITY_HEADER) {
        return Ok((StatusState::AuthRequired, None));
    }
    if !headers.starts_with("HTTP/1.1 200 ") {
        return Err(occupied());
    }
    let message: Value = serde_json::from_str(body).map_err(|_| occupied())?;
    if message["result"]["serverInfo"]["name"] != "branchline" {
        return Err(occupied());
    }
    let state = if has_flag(headers, CLIENT_ACTIVITY_HEADER) {
        StatusState::ClientActive
    } else {
        StatusState::Running
    };
    Ok((
        state,
        message["result"]["repoId"].as_str().map(str::to_owned),
    ))
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum StatusState {
    Stopped,
    Running,
    ClientActive,
    AuthRequired,
    Unavailable,
}

#[derive(Serialize)]
pub(crate) struct Status {
    port: u16,
    state: StatusState,
    detail: Option<String>,
    repo_id: Option<String>,
}

pub(crate) fn status(checkout: Option<&str>) -> Result<Status, String> {
    let settings = config::read(&config::path()?)?.unwrap_or_default();
    let port = configured_port(&settings)?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let (state, detail, repo_id) = match configured_token()
        .and_then(|token| probe_checkout(addr, false, token.as_ref(), checkout))
    {
        Ok((StatusState::Stopped, _)) if !settings.mcp_auto_start => (
            StatusState::Stopped,
            Some("Automatic MCP startup is disabled.".into()),
            None,
        ),
        Ok((state, repo_id)) => (state, None, repo_id),
        Err(error) => (StatusState::Unavailable, Some(error), None),
    };
    Ok(Status {
        port,
        state,
        detail,
        repo_id,
    })
}

fn exchange(
    mut stream: TcpStream,
    addr: SocketAddr,
    path: &str,
    headers: &str,
    request: &str,
    timeout: Duration,
) -> io::Result<Vec<u8>> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{headers}Content-Length: {}\r\n\r\n{request}",
        request.len()
    )?;
    let mut response = Vec::new();
    stream.take(256 * 1024).read_to_end(&mut response)?;
    Ok(response)
}

fn desktop_headers(token: Option<&HeaderValue>) -> Result<String, String> {
    let mut headers = format!("{IDENTITY_HEADER}: 1\r\n");
    if let Some(token) = &token {
        let token = token.to_str().map_err(|e| e.to_string())?;
        headers.push_str(&format!("Authorization: {token}\r\n"));
    }
    Ok(headers)
}

fn post_desktop(
    addr: SocketAddr,
    path: &str,
    request: &str,
    operation: &str,
) -> Result<Value, String> {
    let token = configured_token()?;
    let headers = desktop_headers(token.as_ref())?;
    let mut attempts = 0;
    let response = loop {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_millis(350))
            .map_err(|e| format!("Could not connect to Branchline MCP at {addr}: {e}"))?;
        let response = exchange(
            stream,
            addr,
            path,
            &headers,
            request,
            Duration::from_secs(15),
        )
        .map_err(|e| format!("Could not {operation} with Branchline MCP: {e}"))?;
        if response.starts_with(b"HTTP/1.1 503 ") && attempts < 3 {
            attempts += 1;
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        break response;
    };
    if response.starts_with(b"HTTP/1.1 401 ") {
        return Err(
            "Branchline MCP requires the desktop and server to use the same BRANCHLINE_MCP_TOKEN."
                .into(),
        );
    }
    if response.starts_with(b"HTTP/1.1 404 ") {
        return Err(format!(
            "Restart the running Branchline MCP server with the updated executable to {operation}."
        ));
    }
    if response.starts_with(b"HTTP/1.1 200 ") {
        if let Some((_, body)) = std::str::from_utf8(&response)
            .ok()
            .and_then(|s| s.split_once("\r\n\r\n"))
        {
            if let Ok(message) = serde_json::from_str::<Value>(body) {
                if let Some(error) = message["error"].as_str() {
                    return Err(format!(
                        "Could not {operation} with Branchline MCP: {error}"
                    ));
                }
                return Ok(message);
            }
        }
    }
    Err(format!(
        "Branchline MCP on port {} could not {operation}.",
        addr.port()
    ))
}

fn register(addr: SocketAddr, root: &str) -> Result<(), String> {
    let request = serde_json::json!({"path": root}).to_string();
    let response = post_desktop(addr, REGISTER_PATH, &request, "register the checkout")?;
    if response["repoId"].is_string() {
        return Ok(());
    }
    Err(format!(
        "Branchline MCP on port {} did not accept the checkout.",
        addr.port()
    ))
}

#[derive(Serialize)]
pub(crate) struct CommentPushResult {
    pub added: usize,
    pub existing: usize,
}

#[cfg(windows)]
pub(crate) fn push_comments(path: &str) -> Result<CommentPushResult, String> {
    let root = PathBuf::from(git::path_arg(path)?);
    if !git::is_wsl_checkout(&root) {
        return Err("Open a WSL checkout in Branchline before pushing comments.".into());
    }
    let settings = config::read(&config::path()?)?.unwrap_or_default();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, configured_port(&settings)?));
    let repo = git::open_repo(&root)?;
    let store = crate::review::Store::open()?;
    let comments = store.notes(&repo)?;
    if comments.is_empty() {
        return Ok(CommentPushResult {
            added: 0,
            existing: 0,
        });
    }
    let source = store.comment_source()?;
    send_comments(addr, path, &source, &comments)
}

#[cfg(any(windows, test))]
fn send_comments(
    addr: SocketAddr,
    path: &str,
    source: &str,
    comments: &[Value],
) -> Result<CommentPushResult, String> {
    let request = |comments: &[Value]| {
        serde_json::json!({
            "path": path, "source": source, "comments": comments
        })
        .to_string()
    };
    let send = |part: &[Value]| -> Result<usize, String> {
        let response = post_desktop(
            addr,
            super::COMMENT_PUSH_PATH,
            &request(part),
            "push comments to WSL",
        )?;
        response["added"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n <= part.len())
            .ok_or("Branchline MCP did not report how many comments it saved.".into())
    };
    let base_size = request(&[]).len();
    let mut batch_size = base_size;
    let mut start = 0;
    let mut added = 0;
    for (index, comment) in comments.iter().enumerate() {
        let size = comment.to_string().len() + 1;
        if base_size + size > super::COMMENT_PUSH_LIMIT {
            return Err(format!("Comment {} is too large to push.", comment["id"]));
        }
        if batch_size + size > super::COMMENT_PUSH_LIMIT {
            added += send(&comments[start..index])?;
            start = index;
            batch_size = base_size;
        }
        batch_size += size;
    }
    if start < comments.len() {
        added += send(&comments[start..])?;
    }
    Ok(CommentPushResult {
        added,
        existing: comments.len() - added,
    })
}

pub fn ensure_running(root: &str) -> Result<(), String> {
    let settings = config::read(&config::path()?)?.unwrap_or_default();
    if !settings.mcp_auto_start {
        return Ok(());
    }
    let port = configured_port(&settings)?;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    if probe(addr, true, None)? != StatusState::Stopped {
        return register(addr, root);
    }

    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(executable);
    command
        .args(["--mcp", "--port", &port.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if settings.mcp_repositories.is_empty() {
        command.arg("--").arg(PathBuf::from(git::path_arg(root)?));
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        command.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("Could not start Branchline MCP: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let result = loop {
        match probe(addr, false, None) {
            Ok(StatusState::Stopped) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(60));
            }
            Ok(StatusState::Stopped) => {
                break Err(format!(
                    "Branchline MCP did not start on port {port} in time."
                ))
            }
            Ok(_) => break register(addr, root),
            Err(error) => break Err(error),
        }
    };
    // Wait in the background so a stopped child is reaped without tying its
    // lifetime to this desktop window.
    thread::spawn(move || {
        let _ = child.wait();
    });
    result
}

#[cfg(test)]
mod tests {
    include!("desktop_tests.rs");
}
