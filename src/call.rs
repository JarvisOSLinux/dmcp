//! Call tools on MCP servers.
//!
//! Connects to a server via its transport (stdio, SSE, WebSocket) and invokes tools.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};
use rmcp::transport::TokioChildProcess;
use rmcp::ServiceExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::task::JoinHandle;

use crate::discovery::{get_manifest_path, get_server, Scope};
use crate::elevation::{is_elevated, re_exec_elevated, AUTH_WAITING_NOTICE_SUDO};
use crate::models::{Manifest, Transport};
use crate::paths::Paths;
use crate::run::config_to_env;

/// Build the request for `call_tool`: the tool's name and its arguments.
/// rmcp 3.x made `CallToolRequestParams` non-exhaustive, so construction goes
/// through its builder rather than a struct literal.
fn call_params(
    tool_name: &str,
    args_obj: serde_json::Map<String, serde_json::Value>,
) -> CallToolRequestParams {
    let params = CallToolRequestParams::new(tool_name.to_string());
    if args_obj.is_empty() {
        params
    } else {
        params.with_arguments(args_obj)
    }
}

/// Errors from calling tools.
#[derive(Debug)]
pub enum CallError {
    ServerNotFound(String),
    NoTransports,
    NoTransportForHost(crate::transport::NoTransportForHost),
    NoStdioTransport,
    /// The manifest lists `requiredFeatures` this dmcp doesn't have.
    UnmetFeatures(crate::features::Unmet),
    /// A system-scope server declares an execution backend. Carries the whole
    /// refusal, which `crate::execution` owns so every surface says the same
    /// thing.
    ExecutionInSystemScope(String),
    SystemScopeRequiresElevation(String),
    ElevationFailed(String, String),
    /// [`CallError::ElevationFailed`] when the child elevated with `sudo -A`.
    SudoElevationFailed(String, String),
    ElevationTimedOut(String, u64),
    RemoteNotSupported(String),
    ConnectionFailed(String),
    ToolCallFailed(String),
    /// Nobody reads the result any more: whoever started the call was killed
    /// or exited while the tool ran, so the server was stopped.
    CallerGone(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::ServerNotFound(id) => write!(f, "Server not found: {}", id),
            CallError::NoTransports => write!(f, "No transports defined"),
            CallError::NoTransportForHost(e) => write!(f, "{}", e),
            CallError::NoStdioTransport => write!(f, "Server has no stdio transport"),
            CallError::UnmetFeatures(u) => write!(f, "Refusing to run this server: {}", u),
            CallError::ExecutionInSystemScope(msg) => write!(f, "{}", msg),
            CallError::SystemScopeRequiresElevation(id) => write!(
                f,
                "System-scope server '{}' needs root and no elevation path is \
                 available from here. Run it through the `dmcp call` CLI, or \
                 use a user-scope server.",
                id
            ),
            CallError::ElevationFailed(id, detail) => write!(
                f,
                "Elevation for system-scope server '{}' was not granted: {}. \
                 polkit denies a non-active session (SSH, headless, a system \
                 unit) outright and does not prompt; from a desktop session the \
                 prompt may have been dismissed. On a headless or service \
                 deployment this is structural, not a dismissed prompt: a human \
                 with root can authorize it by installing a polkit rule for \
                 org.jarvisos.dmcp.run-system-server (see the Elevation section \
                 of the README). That rule lives in root-owned \
                 /etc/polkit-1/rules.d/, so an agent cannot install it for \
                 itself — which is the point.",
                id,
                detail.trim()
            ),
            CallError::SudoElevationFailed(id, detail) => write!(
                f,
                "Elevation for system-scope server '{}' through sudo was not \
                 granted: {}. sudo asked for the password through the askpass \
                 program in DMCP_SUDO_ASKPASS (JARVIS's password popup); the \
                 request was cancelled or refused there, or sudo did not accept \
                 the password.",
                id,
                detail.trim()
            ),
            CallError::ElevationTimedOut(id, secs) => write!(
                f,
                "Authentication for system-scope server '{}' did not complete \
                 within {}s (set DMCP_ELEVATION_TIMEOUT_SECS to change). This \
                 bounds only the pre-authentication window, not the command's \
                 own runtime — a long-running authorized job is not affected. \
                 The elevation subtree was killed, but a job holder that \
                 detached itself (double-fork + setsid) may have outlived that \
                 kill and could still be running as root.",
                id, secs
            ),
            CallError::RemoteNotSupported(t) => {
                write!(f, "Remote transport not yet supported: {}", t)
            }
            CallError::ConnectionFailed(e) => write!(f, "Connection failed: {}", e),
            CallError::ToolCallFailed(e) => write!(f, "Tool call failed: {}", e),
            CallError::CallerGone(id) => write!(
                f,
                "The call to '{}' was stopped: whoever started it stopped \
                 reading its result before the tool answered.",
                id
            ),
        }
    }
}

impl std::error::Error for CallError {}

impl From<crate::transport::SelectError> for CallError {
    fn from(e: crate::transport::SelectError) -> Self {
        match e {
            crate::transport::SelectError::Missing => CallError::NoTransports,
            crate::transport::SelectError::ForeignHost(detail) => {
                CallError::NoTransportForHost(detail)
            }
            crate::transport::SelectError::Unmet(u) => CallError::UnmetFeatures(u),
        }
    }
}

/// True when invoking a tool requires re-executing dmcp as root: the target is a
/// system-scoped stdio server (its process — and therefore every command it
/// runs — must be privileged) and we are not already elevated. User-scope
/// servers and remote (SSE/WebSocket) transports never elevate.
///
/// The transport passed here is the one this host will actually launch, not
/// entry zero: a manifest that pairs a remote endpoint for one platform with a
/// stdio launch line for another would otherwise decide elevation from a
/// transport nobody is about to spawn.
fn needs_system_elevation(scope: Scope, selected: Option<&Transport>, elevated: bool) -> bool {
    !elevated && scope == Scope::System && matches!(selected, Some(Transport::Stdio { .. }))
}

/// Set on a child spawned purely to elevate, so it can never spawn another.
/// If pkexec failed in the child, the answer is the refusal, not a second
/// attempt — without this a denial would recurse until the box gave out.
/// `pub(crate)` so `elevation::re_exec_elevated` can gate the delegation
/// sentinel flag on it (see below).
pub(crate) const DELEGATED_ENV: &str = "DMCP_ELEVATION_DELEGATED";

/// Argv flag `re_exec_elevated` appends when re-execing a *delegated*
/// elevation, so the now-root process announces (via `emit_elevation_sentinel`)
/// that it is past authentication. pkexec/sudo strip the environment, so this
/// hand-off cannot ride an env var — it rides the argv, and `main` strips it
/// back off with `strip_elevation_sentinel_flag` before clap ever sees it.
pub const ELEVATION_SENTINEL_FLAG: &str = "--dmcp-internal-elevation-authenticated";

/// The line the re-exec'd, now-root delegated process writes to stderr once it
/// is past pkexec and about to do its work (issue #51). The parent's stderr
/// relay watches for exactly these bytes to cancel the pre-auth deadline, then
/// strips them so they never reach the caller's stderr. The `\x01` (SOH)
/// bracketing makes collision with real server stderr effectively impossible,
/// and the trailing newline is part of the marker so stripping removes the
/// whole line, leaving no blank behind.
pub const ELEVATION_SENTINEL: &str = "\u{1}dmcp:elevation-authenticated\u{1}\n";

/// Remove the delegation sentinel flag from a process's argv, reporting whether
/// it was present. `main` runs this before `Cli::parse_from` so the internal
/// flag never reaches clap; a present flag means "this process is the now-root
/// end of a delegated elevation — emit the sentinel." Operates on `OsString`
/// so a non-UTF-8 argv element passes through untouched instead of panicking,
/// as clap's own `args_os()` parsing would tolerate it.
pub fn strip_elevation_sentinel_flag(args: Vec<OsString>) -> (Vec<OsString>, bool) {
    strip_internal_flag(args, ELEVATION_SENTINEL_FLAG)
}

/// Remove an internal argv flag, reporting whether it was present.
pub fn strip_internal_flag(args: Vec<OsString>, flag: &str) -> (Vec<OsString>, bool) {
    let mut found = false;
    let kept: Vec<OsString> = args
        .into_iter()
        .filter(|a| {
            if a.as_os_str() == OsStr::new(flag) {
                found = true;
                false
            } else {
                true
            }
        })
        .collect();
    (kept, found)
}

/// Write the elevation sentinel to stderr and flush it, so the parent's relay
/// sees it promptly. Called from `main` only when the delegation flag was
/// present, i.e. only in the re-exec'd, now-root delegated process.
pub fn emit_elevation_sentinel() {
    use std::io::Write;
    let mut err = std::io::stderr();
    let _ = err.write_all(ELEVATION_SENTINEL.as_bytes());
    let _ = err.flush();
}

/// How long to wait for the relay to hand back its retained bytes once the
/// child is gone. EOF normally arrives instantly then; the bound exists
/// because a server can leak its stderr fd into a longer-lived grandchild,
/// and a pipe that will never close must not hang the call.
const RELAY_DRAIN_SECS: u64 = 5;

/// Cap on the stderr RETAINED for failure detail: the most recent 64 KiB.
/// The tail is kept because the end of stderr is where the failure reason
/// lives — the final traceback, the last error line — while the head is
/// startup noise. Without the cap a flooding server balloons memory for the
/// whole call and turns the error text (which `dmcp serve` delivers verbatim
/// to the LLM as the tool-result error) into a prompt-sized payload. The live
/// relay onto dmcp's own stderr is deliberately NOT capped: the caller
/// consumes that stream incrementally, so it costs nothing to keep whole.
const STDERR_RETAIN_MAX: usize = 64 * 1024;

/// Prefixed to the failure detail when retention dropped earlier bytes, so a
/// reader knows the text is a tail, not the whole story.
const STDERR_TRUNCATION_MARKER: &str = "[stderr truncated to last 64 KiB]";

/// The bounded tail of a child's stderr, kept for failure detail.
#[derive(Debug, Default)]
struct RetainedStderr {
    bytes: Vec<u8>,
    truncated: bool,
    /// The elevation sentinel went by: the child got past authentication.
    authenticated: bool,
}

impl RetainedStderr {
    /// Append bytes, keeping only the most recent `STDERR_RETAIN_MAX` (the tail,
    /// where the failure reason lives) and flagging that earlier bytes were
    /// dropped. Shared by both relays so the cap behaves identically.
    fn push(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        if self.bytes.len() > STDERR_RETAIN_MAX {
            let excess = self.bytes.len() - STDERR_RETAIN_MAX;
            self.bytes.drain(..excess);
            self.truncated = true;
        }
    }

    /// The failure-detail text: the retained tail, trimmed, prefixed with the
    /// truncation marker when earlier bytes were dropped. `None` when nothing
    /// beyond whitespace was retained.
    fn detail(&self) -> Option<String> {
        let text = String::from_utf8_lossy(&self.bytes);
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        Some(if self.truncated {
            format!("{} {}", STDERR_TRUNCATION_MARKER, text)
        } else {
            text.to_string()
        })
    }
}

/// Tee a child's stderr onto `sink` (dmcp's own stderr) as it arrives, while
/// retaining the most recent `STDERR_RETAIN_MAX` bytes for failure detail
/// (#49). Raw chunks, never lines: a prompt like "Proceed? [Y/n] " has no
/// trailing newline and must still flow through promptly. The task also keeps
/// draining after a failed sink write, so a caller that closed our stderr
/// cannot back-pressure the child into a wedge — the old wait_with_output
/// drained both pipes unconditionally too.
fn relay_stderr<R, W>(mut source: R, mut sink: W) -> JoinHandle<RetainedStderr>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut retained = RetainedStderr::default();
        let mut buf = [0u8; 8192];
        loop {
            match source.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    retained.push(&buf[..n]);
                    if sink.write_all(&buf[..n]).await.is_ok() {
                        let _ = sink.flush().await;
                    }
                }
            }
        }
        retained
    })
}

/// First index at which `needle` occurs in `haystack`, or `None`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Length of the longest proper prefix of `sentinel` that `tail` ends with —
/// the number of trailing bytes that might be the start of a sentinel finishing
/// in the next read, and so must be held back. Zero for ordinary text, which is
/// why non-sentinel stderr flows through with no delay.
fn trailing_prefix_len(tail: &[u8], sentinel: &[u8]) -> usize {
    let max = tail.len().min(sentinel.len().saturating_sub(1));
    (1..=max)
        .rev()
        .find(|&k| tail[tail.len() - k..] == sentinel[..k])
        .unwrap_or(0)
}

/// Split accumulated stderr into (bytes safe to emit now, bytes still pending,
/// whether a full sentinel was removed). Every complete `sentinel` occurrence is
/// excised; of what remains, only a trailing partial-sentinel prefix is held
/// back, so a sentinel straddling two reads is still caught while all other
/// bytes pass through immediately. Pure, so the boundary cases are unit-tested.
fn scan_sentinel(pending: &[u8], sentinel: &[u8]) -> (Vec<u8>, Vec<u8>, bool) {
    let mut emit = Vec::new();
    let mut rest = pending;
    let mut found = false;
    while let Some(pos) = find_subslice(rest, sentinel) {
        emit.extend_from_slice(&rest[..pos]);
        rest = &rest[pos + sentinel.len()..];
        found = true;
    }
    let hold = trailing_prefix_len(rest, sentinel);
    let (now, keep) = rest.split_at(rest.len() - hold);
    emit.extend_from_slice(now);
    (emit, keep.to_vec(), found)
}

/// Like [`relay_stderr`], but for the delegated-elevation stream: it also
/// watches for the [`ELEVATION_SENTINEL`] the now-root child emits once past
/// pkexec, notifies `on_authenticated` the first time it sees it, and strips it
/// from both the teed output and the retained failure detail — the marker is
/// internal and must never reach the caller's stderr. Everything else is
/// forwarded raw and retained exactly as the plain relay does.
fn relay_stderr_watching_sentinel<R, W>(
    mut source: R,
    mut sink: W,
    sentinel: &'static [u8],
    on_authenticated: std::sync::Arc<tokio::sync::Notify>,
) -> JoinHandle<RetainedStderr>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut retained = RetainedStderr::default();
        let mut pending: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        let mut fired = false;
        loop {
            match source.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    pending.extend_from_slice(&buf[..n]);
                    let (emit, keep, found) = scan_sentinel(&pending, sentinel);
                    pending = keep;
                    if found && !fired {
                        fired = true;
                        retained.authenticated = true;
                        on_authenticated.notify_one();
                    }
                    if !emit.is_empty() {
                        retained.push(&emit);
                        if sink.write_all(&emit).await.is_ok() {
                            let _ = sink.flush().await;
                        }
                    }
                }
            }
        }
        // EOF: whatever is still held back can no longer complete a sentinel, so
        // flush it rather than swallow a trailing sentinel-prefix of real text.
        if !pending.is_empty() {
            retained.push(&pending);
            if sink.write_all(&pending).await.is_ok() {
                let _ = sink.flush().await;
            }
        }
        retained
    })
}

/// Collect what the relay retained. Bounded: past the drain window the relay
/// is aborted rather than awaited, because the only way EOF is still pending
/// is an fd held open by something that outlived the server.
async fn finish_relay(relay: Option<JoinHandle<RetainedStderr>>) -> RetainedStderr {
    let Some(mut handle) = relay else {
        return RetainedStderr::default();
    };
    match tokio::time::timeout(Duration::from_secs(RELAY_DRAIN_SECS), &mut handle).await {
        Ok(Ok(retained)) => retained,
        Ok(Err(_)) => RetainedStderr::default(),
        Err(_) => {
            handle.abort();
            RetainedStderr::default()
        }
    }
}

/// Append the retained server stderr to a failed call's error text. Only the
/// variants that mean "the server misbehaved" carry it — that is where the
/// explanation (a traceback, a missing dependency) actually lives.
fn attach_stderr_detail(err: CallError, stderr: &RetainedStderr) -> CallError {
    let Some(text) = stderr.detail() else {
        return err;
    };
    match err {
        CallError::ConnectionFailed(d) => {
            CallError::ConnectionFailed(format!("{}; server stderr: {}", d, text))
        }
        CallError::ToolCallFailed(d) => {
            CallError::ToolCallFailed(format!("{}; server stderr: {}", d, text))
        }
        other => other,
    }
}

/// What an unelevated caller should do about the server it is about to invoke.
#[derive(Debug, PartialEq, Eq)]
enum ElevationPlan {
    /// Run it here: user scope, a remote transport, or we are already root.
    Direct,
    /// Spawn a child `dmcp call`, which re-execs through pkexec and prompts.
    Delegate,
    /// Elevation is needed but unreachable — report rather than mis-run.
    Refuse,
}

/// Decide how a system-scope stdio server gets its root (#45).
///
/// `dmcp serve` cannot elevate *itself* — re-execing through pkexec would
/// replace the daemon, and it may be headless. But it does not need to: it can
/// spawn a **child** `dmcp call`, which re-execs through pkexec on its own and
/// lets polkit raise the prompt (the action sets `allow_gui`, precisely so a
/// caller with no TTY can be answered graphically). The child runs the server as
/// root, prints the tool result, and exits — so the privilege dies with the
/// command instead of becoming a standing capability. This is the same shape
/// dispatch already uses to reach dmcp.
///
/// Two things must stay true. A child spawned to elevate never delegates again,
/// or a polkit denial would recurse. And when polkit refuses outright — it
/// denies a non-active session rather than prompting — the caller gets a clear
/// error instead of a tool silently running at the invoking user's uid.
///
/// The predicate that decides the CLI's own re-exec decides this too, so the two
/// surfaces cannot drift on what "needs root" means.
fn plan_elevation(
    scope: Scope,
    selected: Option<&Transport>,
    elevated: bool,
    already_delegated: bool,
) -> ElevationPlan {
    if !needs_system_elevation(scope, selected, elevated) {
        return ElevationPlan::Direct;
    }
    if already_delegated {
        return ElevationPlan::Refuse;
    }
    ElevationPlan::Delegate
}

/// Argv (after the program name) for the delegated `dmcp call`. Mirrors the
/// one-shot CLI invocation byte-for-byte — no `--session`, because an elevated
/// server must not outlive the command that needed it.
fn elevated_cli_args(
    id: &str,
    tool_name: &str,
    arguments: Option<&serde_json::Value>,
) -> Vec<String> {
    let mut args = vec!["call".to_string(), id.to_string(), tool_name.to_string()];
    if let Some(v) = arguments {
        if !v.is_null() && v != &serde_json::json!({}) {
            args.push("--args".to_string());
            args.push(v.to_string());
        }
    }
    args
}

/// How long to wait for the human to answer polkit before giving up.
fn elevation_timeout_secs() -> u64 {
    std::env::var("DMCP_ELEVATION_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|s| *s > 0)
        .unwrap_or(180)
}

/// Map the delegated CLI's exit into a tool result, mirroring how `dmcp call`
/// reports: 0 is success, 2 is a tool-reported error (its status rides the exit
/// code, never a sentinel in the output), anything else failed to elevate —
/// unless the child got past authentication (`authenticated`, the sentinel
/// went by), when the server failed as root and the password was not refused.
fn result_from_cli_exit(
    code: Option<i32>,
    stdout: String,
    stderr: String,
    id: &str,
    authenticated: bool,
) -> Result<CallToolResult, CallError> {
    match code {
        Some(0) => Ok(CallToolResult::success(vec![ContentBlock::text(stdout)])),
        Some(2) => Ok(CallToolResult::error(vec![ContentBlock::text(stdout)])),
        _ if authenticated => Err(CallError::ToolCallFailed(format!(
            "system-scope server '{}' was elevated (the password was accepted), \
             then failed: {}",
            id,
            match code {
                Some(c) if stderr.trim().is_empty() => format!("exit status {}", c),
                None if stderr.trim().is_empty() => "killed by a signal".to_string(),
                _ => stderr.trim().to_string(),
            }
        ))),
        _ => {
            // The child names the program it elevates with before it asks
            // (`elevation::re_exec_elevated`).
            let by_sudo = stderr.contains(AUTH_WAITING_NOTICE_SUDO);
            let detail = if stderr.trim().is_empty() {
                match code {
                    Some(c) => format!("elevation helper exited with status {}", c),
                    None => "elevation helper was killed by a signal".to_string(),
                }
            } else {
                stderr
            };
            Err(if by_sudo {
                CallError::SudoElevationFailed(id.to_string(), detail)
            } else {
                CallError::ElevationFailed(id.to_string(), detail)
            })
        }
    }
}

/// Outcome of the pre-authentication race in [`wait_for_auth_or_deadline`].
#[derive(Debug, PartialEq, Eq)]
enum PreAuth<T> {
    /// The whole call finished before we saw the sentinel or the deadline (a
    /// fast tool, or a child that failed before running its server).
    Completed(T),
    /// The child crossed pkexec and emitted the sentinel: authentication
    /// succeeded, so the pre-auth deadline no longer applies.
    Authenticated,
    /// No sentinel within the window: authentication genuinely never completed.
    TimedOut,
}

/// Bound ONLY the pre-authentication phase (issue #51). The elevation timeout
/// used to wrap the child's stdout-read-to-EOF, which only reaches EOF when the
/// child exits — so it bounded the entire tool call, and any authorized job
/// running past the window (`pacman -Syu`) died with a false "auth never
/// completed" while its detached holder kept going as root. Here the deadline
/// races the sentinel (auth succeeded, drop it) and completion (a fast call);
/// only its expiry with neither means authentication really failed.
///
/// `complete` is a reborrow (`Pin<&mut _>`), so on `Authenticated` the caller
/// keeps the partially-driven future and awaits it with no further deadline.
async fn wait_for_auth_or_deadline<F: std::future::Future>(
    complete: std::pin::Pin<&mut F>,
    authenticated: &tokio::sync::Notify,
    deadline: Duration,
) -> PreAuth<F::Output> {
    tokio::select! {
        biased;
        out = complete => PreAuth::Completed(out),
        _ = authenticated.notified() => PreAuth::Authenticated,
        _ = tokio::time::sleep(deadline) => PreAuth::TimedOut,
    }
}

/// Run the tool through a child `dmcp call`, which elevates itself via pkexec.
///
/// The child owns its process group and is killed on drop, so a cancelled or
/// timed-out call tears down the pkexec/server subtree instead of leaving a root
/// process behind — with the one caveat the timeout message spells out: a
/// double-forked + setsid job holder can detach from that subtree.
async fn call_tool_elevated(
    id: &str,
    tool_name: &str,
    arguments: Option<serde_json::Value>,
) -> Result<CallToolResult, CallError> {
    let exe = std::env::current_exe().map_err(|e| {
        CallError::ElevationFailed(
            id.to_string(),
            format!("cannot locate the dmcp binary: {}", e),
        )
    })?;

    let mut cmd = Command::new(exe);
    cmd.args(elevated_cli_args(id, tool_name, arguments.as_ref()))
        .env(DELEGATED_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| CallError::ElevationFailed(id.to_string(), format!("cannot spawn: {}", e)))?;

    // The child's stderr — polkit chatter plus whatever its server relays — is
    // teed onto our own as it arrives instead of sitting invisible until exit,
    // while the retained copy still becomes the ElevationFailed detail (#49).
    // This relay also watches for the elevation sentinel and strips it: the
    // parent must not forward the internal marker to its own stderr.
    let authenticated = std::sync::Arc::new(tokio::sync::Notify::new());
    let relay = child.stderr.take().map(|s| {
        relay_stderr_watching_sentinel(
            s,
            tokio::io::stderr(),
            ELEVATION_SENTINEL.as_bytes(),
            authenticated.clone(),
        )
    });

    let secs = elevation_timeout_secs();
    // stdout is read to EOF before the wait, concurrently with the stderr
    // relay task — the same both-pipes-at-once guarantee wait_with_output
    // gave, so neither pipe filling up can wedge the call.
    let complete = async {
        let mut stdout = Vec::new();
        if let Some(mut out) = child.stdout.take() {
            out.read_to_end(&mut stdout).await?;
        }
        let status = child.wait().await?;
        std::io::Result::Ok((status, stdout))
    };
    tokio::pin!(complete);

    let mut past_auth = false;
    let raw = match wait_for_auth_or_deadline(
        complete.as_mut(),
        &authenticated,
        Duration::from_secs(secs),
    )
    .await
    {
        PreAuth::Completed(res) => res,
        // Past authentication: re-authenticating later is acceptable (like
        // sudo), so the command's own runtime is no longer bounded.
        PreAuth::Authenticated => {
            past_auth = true;
            complete.await
        }
        // Genuine auth failure. Returning drops `complete` (releasing its
        // borrow of `child`) and then `child` — kill_on_drop tears down the
        // pkexec/server subtree, save for a detached holder the message warns
        // about.
        PreAuth::TimedOut => return Err(CallError::ElevationTimedOut(id.to_string(), secs)),
    };

    let (status, stdout) =
        raw.map_err(|e| CallError::ElevationFailed(id.to_string(), e.to_string()))?;

    let stderr = finish_relay(relay).await;

    result_from_cli_exit(
        status.code(),
        String::from_utf8_lossy(&stdout).trim_end().to_string(),
        stderr.detail().unwrap_or_default(),
        id,
        past_auth || stderr.authenticated,
    )
}

/// Elevate a `dmcp call` on a system-scoped stdio server to root, mirroring
/// `dmcp run`: re-exec via pkexec so polkit authorizes it under
/// `org.jarvisos.dmcp.run-system-server`. Without this, a system server's tools
/// execute as the invoking user (e.g. `pacman` -> "you cannot perform this
/// operation unless you are root"), defeating the point of system scope (#33).
///
/// Call this from the `Call` command handler *before* the async runtime, so the
/// re-exec replaces the whole one-shot invocation; the elevated dmcp then spawns
/// the server as root and its stdout (the tool result) flows back to the caller.
/// Introspection (`list_tools`) is intentionally left unprivileged — it doesn't
/// run commands and the daemon calls it constantly.
pub fn elevate_call_for_system_scope(paths: &Paths, id: &str) {
    if let Some((manifest, scope)) = get_server(paths, id) {
        let selected = crate::transport::select_runnable(&manifest).ok();
        // An execution backend in system scope is refused moments later by the
        // spawn plan; re-execing first would make the human answer a password
        // prompt to reach that refusal.
        let refused = selected.and_then(Transport::execution).is_some();
        if !refused && needs_system_elevation(scope, selected, is_elevated()) {
            re_exec_elevated();
        }
    }
}

/// Resolve the working directory for a stdio server: the manifest's absolute
/// `install_dir` when set, else the directory containing its manifest.json.
/// Shared by the one-shot call path, `dmcp run`, and the session broker so all
/// three spawn servers with the same cwd.
pub fn resolve_stdio_install_dir(paths: &Paths, manifest: &Manifest, id: &str) -> Option<PathBuf> {
    manifest
        .install_dir
        .as_deref()
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .map(|p| p.to_path_buf())
        .or_else(|| get_manifest_path(paths, id).and_then(|p| p.parent().map(|p| p.to_path_buf())))
}

/// Decide everything about a stdio spawn without performing it: program, args,
/// working directory, config-derived env, and the execution backend the
/// transport asks for. The one place that reads an `execution` block, so the
/// one-shot call, `tools`, `run` and the session broker cannot drift on how a
/// server is launched — or on which of them honours a container.
pub fn stdio_spawn_plan(
    paths: &Paths,
    manifest: &Manifest,
    id: &str,
    scope: Scope,
    transport: &Transport,
) -> Result<crate::execution::SpawnPlan, CallError> {
    let Transport::Stdio {
        command,
        args,
        execution,
        ..
    } = transport
    else {
        return Err(CallError::NoStdioTransport);
    };
    if let Some(msg) = crate::execution::system_scope_refusal(scope, execution.as_ref(), id) {
        return Err(CallError::ExecutionInSystemScope(msg));
    }
    let install_dir =
        resolve_stdio_install_dir(paths, manifest, id).ok_or(CallError::NoStdioTransport)?;
    Ok(crate::execution::plan_spawn(
        execution.as_ref(),
        command,
        args.as_deref().unwrap_or_default(),
        &install_dir,
        config_to_env(manifest),
    ))
}

/// Build the tokio `Command` for a stdio MCP server from its spawn plan.
/// Factored out of the one-shot call path so the session broker spawns servers
/// with byte-identical semantics; the one-shot and session paths must not drift
/// in how a server is launched.
///
/// The `EnvFile`, when there is one, is the container's environment: keep it
/// until the server has answered the MCP handshake (see `SpawnPlan::prepare`).
pub fn build_stdio_command(
    paths: &Paths,
    manifest: &Manifest,
    id: &str,
    scope: Scope,
    transport: &Transport,
) -> Result<(Command, Option<crate::execution::EnvFile>), CallError> {
    let plan = stdio_spawn_plan(paths, manifest, id, scope, transport)?;
    // The host resolves only the program it starts: behind a backend that is
    // `docker` or the wrapper, and the launch line runs wherever it takes it.
    let program = crate::pathext::launch_program(&plan.program)
        .map_err(|e| CallError::ConnectionFailed(e.to_string()))?;
    let (args, env_file) = plan.prepare().map_err(CallError::ConnectionFailed)?;
    let mut cmd = Command::new(program);
    cmd.args(&args)
        .current_dir(&plan.current_dir)
        .envs(plan.env);
    stop_with_this_process(&mut cmd);
    Ok((cmd, env_file))
}

/// The server is sent SIGTERM when this dmcp dies, however it dies.
///
/// rmcp makes the server the leader of a process group of its own, so killing
/// dmcp's group (dispatch's kill) reaches dmcp and not the server, which would
/// otherwise run on until its work is done. A SIGKILLed dmcp can do nothing
/// itself; the kernel's parent-death signal still reaches the server.
#[cfg(target_os = "linux")]
fn stop_with_this_process(cmd: &mut Command) {
    let parent = std::process::id();
    // SAFETY: between fork and exec the hook makes only prctl and getppid
    // system calls and touches no lock or allocation.
    unsafe {
        cmd.pre_exec(move || {
            nix::sys::prctl::set_pdeathsig(nix::sys::signal::Signal::SIGTERM)
                .map_err(std::io::Error::from)?;
            // dmcp may have died before the signal was armed.
            if nix::unistd::getppid().as_raw() as u32 != parent {
                return Err(std::io::Error::other("dmcp exited as its server started"));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn stop_with_this_process(_cmd: &mut Command) {}

/// Call a tool on an installed MCP server.
pub async fn call_tool(
    paths: &Paths,
    id: &str,
    tool_name: &str,
    arguments: Option<serde_json::Value>,
) -> Result<CallToolResult, CallError> {
    let (manifest, scope) =
        get_server(paths, id).ok_or_else(|| CallError::ServerNotFound(id.to_string()))?;

    let primary = crate::transport::select_runnable(&manifest)?;

    // Before elevation, not after: the two are incompatible, so delegating a
    // call that is going to be refused anyway would spend a password prompt on it.
    if let Some(msg) = crate::execution::system_scope_refusal(scope, primary.execution(), id) {
        return Err(CallError::ExecutionInSystemScope(msg));
    }

    // A system-scope stdio server's tools must run as root. The CLI has already
    // re-exec'd by now; an unelevated caller (the agent surface) hands the call
    // to a child that elevates itself, so the tool runs at the right uid instead
    // of silently at the invoking user's (#45).
    match plan_elevation(
        scope,
        Some(primary),
        is_elevated(),
        std::env::var_os(DELEGATED_ENV).is_some(),
    ) {
        ElevationPlan::Direct => {}
        ElevationPlan::Delegate => return call_tool_elevated(id, tool_name, arguments).await,
        ElevationPlan::Refuse => {
            return Err(CallError::SystemScopeRequiresElevation(id.to_string()))
        }
    }

    match primary {
        Transport::Stdio { .. } => {
            call_tool_stdio(paths, &manifest, id, scope, primary, tool_name, arguments).await
        }
        Transport::Sse { url, .. } => call_tool_remote(url, "sse", tool_name, arguments).await,
        Transport::WebSocket { ws_url, .. } => {
            call_tool_remote(ws_url, "websocket", tool_name, arguments).await
        }
    }
}

async fn call_tool_stdio(
    paths: &Paths,
    manifest: &Manifest,
    id: &str,
    scope: Scope,
    transport: &Transport,
    tool_name: &str,
    arguments: Option<serde_json::Value>,
) -> Result<CallToolResult, CallError> {
    let (cmd, _env_file) = build_stdio_command(paths, manifest, id, scope, transport)?;

    // Piped instead of rmcp's inherited default: the relay keeps the same live
    // view a caller had under inheritance, and the retained copy lets a failed
    // call say why instead of pointing at a log nobody captured (#49). The
    // JSON-RPC wire (stdout) is untouched.
    let (transport, child_stderr) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CallError::ConnectionFailed(e.to_string()))?;
    let relay = child_stderr.map(|s| relay_stderr(s, tokio::io::stderr()));

    let outcome = drive_stdio_call(transport, id, tool_name, arguments).await;

    // The server is gone by now (cancelled, or its transport dropped and the
    // child reaped), so the relay is at EOF; draining it here keeps trailing
    // stderr ahead of the result we are about to report.
    let retained = finish_relay(relay).await;
    outcome.map_err(|e| attach_stderr_detail(e, &retained))
}

async fn drive_stdio_call(
    transport: TokioChildProcess,
    id: &str,
    tool_name: &str,
    arguments: Option<serde_json::Value>,
) -> Result<CallToolResult, CallError> {
    let client = crate::elicit::ServerClient::unattended(id)
        .serve(transport)
        .await
        .map_err(|e| CallError::ConnectionFailed(e.to_string()))?;

    let args_obj = arguments
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let result = tokio::select! {
        r = client.call_tool(call_params(tool_name, args_obj)) => {
            r.map_err(|e| CallError::ToolCallFailed(e.to_string()))
        }
        () = caller_gone() => Err(CallError::CallerGone(id.to_string())),
    };

    // Cancelled on the error path too, not just success: the relay behind this
    // call drains at EOF, and EOF only comes once the child is gone. For a
    // caller that went away this is the stop: rmcp closes the server's stdin,
    // then signals its process group.
    client.cancel().await.ok();

    result
}

/// How often a running call checks that its result still has a reader.
const CALLER_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// Resolves once nothing reads this process's stdout, where the result goes.
///
/// Killing whoever started the call does not reach the server: rmcp gives it a
/// process group of its own, and the root half of an elevation is out of the
/// caller's reach whatever the group. A pipe whose reader has gone reports
/// POLLERR (a terminal that hung up, POLLHUP), so this notices every way the
/// caller can go, its own death included. A file or /dev/null never does.
#[cfg(unix)]
async fn caller_gone() {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use std::os::fd::AsFd;
    let stdout = std::io::stdout();
    loop {
        let mut fds = [PollFd::new(stdout.as_fd(), PollFlags::empty())];
        if poll(&mut fds, PollTimeout::ZERO).is_ok() {
            let revents = fds[0].revents().unwrap_or(PollFlags::empty());
            if revents.intersects(PollFlags::POLLERR | PollFlags::POLLHUP)
                && !revents.contains(PollFlags::POLLNVAL)
            {
                return;
            }
        }
        tokio::time::sleep(CALLER_CHECK_INTERVAL).await;
    }
}

#[cfg(not(unix))]
async fn caller_gone() {
    std::future::pending().await
}

async fn call_tool_remote(
    url: &str,
    _transport_type: &str,
    tool_name: &str,
    arguments: Option<serde_json::Value>,
) -> Result<CallToolResult, CallError> {
    use rmcp::transport::StreamableHttpClientTransport;
    use std::sync::Arc;

    let transport = StreamableHttpClientTransport::from_uri(Arc::from(url));

    let client = crate::elicit::ServerClient::unattended(url)
        .serve(transport)
        .await
        .map_err(|e| CallError::ConnectionFailed(e.to_string()))?;

    let args_obj = arguments
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let result = client
        .call_tool(call_params(tool_name, args_obj))
        .await
        .map_err(|e| CallError::ToolCallFailed(e.to_string()))?;

    client.cancel().await.ok();

    Ok(result)
}

/// List tools available on a server.
pub async fn list_tools(paths: &Paths, id: &str) -> Result<Vec<rmcp::model::Tool>, CallError> {
    let (manifest, scope) =
        get_server(paths, id).ok_or_else(|| CallError::ServerNotFound(id.to_string()))?;

    let primary = crate::transport::select_runnable(&manifest)?;

    match primary {
        Transport::Stdio { .. } => list_tools_stdio(paths, &manifest, id, scope, primary).await,
        Transport::Sse { url, .. } => list_tools_remote(url).await,
        Transport::WebSocket { ws_url, .. } => list_tools_remote(ws_url).await,
    }
}

async fn list_tools_stdio(
    paths: &Paths,
    manifest: &Manifest,
    id: &str,
    scope: Scope,
    transport: &Transport,
) -> Result<Vec<rmcp::model::Tool>, CallError> {
    let (cmd, _env_file) = build_stdio_command(paths, manifest, id, scope, transport)?;

    let transport =
        TokioChildProcess::new(cmd).map_err(|e| CallError::ConnectionFailed(e.to_string()))?;

    let client = crate::elicit::ServerClient::unattended(id)
        .serve(transport)
        .await
        .map_err(|e| CallError::ConnectionFailed(e.to_string()))?;

    let tools = client
        .list_tools(Default::default())
        .await
        .map_err(|e| CallError::ToolCallFailed(e.to_string()))?;

    client.cancel().await.ok();

    Ok(tools.tools)
}

async fn list_tools_remote(url: &str) -> Result<Vec<rmcp::model::Tool>, CallError> {
    use rmcp::transport::StreamableHttpClientTransport;
    use std::sync::Arc;

    let transport = StreamableHttpClientTransport::from_uri(Arc::from(url));

    let client = crate::elicit::ServerClient::unattended(url)
        .serve(transport)
        .await
        .map_err(|e| CallError::ConnectionFailed(e.to_string()))?;

    let tools = client
        .list_tools(Default::default())
        .await
        .map_err(|e| CallError::ToolCallFailed(e.to_string()))?;

    client.cancel().await.ok();

    Ok(tools.tools)
}

/// Format CallToolResult content for display.
///
/// Error status is deliberately NOT encoded in this string. A tool-reported
/// error is signalled out-of-band via a non-zero process exit code (see the
/// `Call` command handler), never a sentinel inside the output — otherwise tool
/// output containing that sentinel could spoof the call's status.
pub fn format_call_result(result: &CallToolResult) -> String {
    let mut out = String::new();
    for c in &result.content {
        if let Some(t) = c.as_text() {
            out.push_str(&t.text);
        }
    }
    out
}

/// Whether a tool call reported an error via rmcp's structured `is_error` flag.
pub fn call_is_error(result: &CallToolResult) -> bool {
    result.is_error.unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::PlatformDecl;

    fn stdio() -> Vec<Transport> {
        vec![Transport::Stdio {
            command: "srv".into(),
            args: None,
            description: None,
            platforms: PlatformDecl::Absent,
            execution: None,
        }]
    }

    fn selected(transports: &[Transport]) -> Option<&Transport> {
        crate::transport::select(Some(transports)).ok()
    }

    /// A manifest whose `installDir` is absolute, so the spawn plan resolves
    /// without an index or a manifest on disk.
    /// A manifest that declares every key in `config`, as the registry's
    /// manifests do: an undeclared key never reaches a spawn (`config_to_env`).
    /// The fixtures' install dir, absolute on this host: Windows calls a path
    /// absolute only with a drive, and an install dir that isn't absolute is
    /// looked up in the index instead (there is none here).
    const APP: &str = if cfg!(windows) {
        "C:/srv/app"
    } else {
        "/srv/app"
    };

    fn manifest_with(transport: serde_json::Value, config: serde_json::Value) -> Manifest {
        let declared: Vec<serde_json::Value> = config
            .as_object()
            .map(|c| c.keys().map(|k| serde_json::json!({"key": k})).collect())
            .unwrap_or_default();
        serde_json::from_value(serde_json::json!({
            "id": "com.test.s",
            "installDir": APP,
            "transports": [transport],
            "configurableProperties": declared,
            "config": config,
        }))
        .expect("fixture manifest must parse")
    }

    fn paths() -> Paths {
        Paths {
            user_sources: PathBuf::from("/home/u/.config/mcp/sources.list"),
            user_install_dir: PathBuf::from("/home/u/.local/share/mcp/installed"),
            system_sources: PathBuf::from("/etc/mcp/sources.list"),
            system_install_dir: PathBuf::from("/usr/share/mcp/installed"),
            vector_index_dir: PathBuf::from("/home/u/.local/share/mcp/vector_index"),
        }
    }

    /// What the spawn plan says will exec, read back for assertions. Read from
    /// `stdio_spawn_plan`, which does no PATH lookup, so a bare `python3` or
    /// `docker` plans the same on every host (Windows resolves through PATHEXT
    /// in `build_stdio_command`, where an uninstalled program is `NotFound`).
    #[derive(Debug)]
    struct Spawned {
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        env: Vec<(String, String)>,
        container_env: Vec<(String, String)>,
    }

    fn plan_for(manifest: &Manifest, scope: Scope) -> Result<Spawned, CallError> {
        let transport = crate::transport::select(manifest.transports.as_deref()).unwrap();
        let plan = stdio_spawn_plan(&paths(), manifest, "com.test.s", scope, transport)?;
        let text =
            |(k, v): (&String, &std::ffi::OsString)| (k.clone(), v.to_string_lossy().into_owned());
        let mut env: Vec<(String, String)> = plan.env.iter().map(text).collect();
        env.sort();
        Ok(Spawned {
            program: plan.program,
            args: plan.args,
            cwd: plan.current_dir,
            env,
            container_env: plan
                .container_env
                .iter()
                .map(|(k, v)| text((k, v)))
                .collect(),
        })
    }

    /// The regression pin. A manifest with no `execution` must produce exactly
    /// the launch this built before execution backends existed: the manifest's
    /// own command and args, the install dir as cwd, config as environment.
    #[test]
    fn a_transport_without_execution_spawns_exactly_as_before() {
        let manifest = manifest_with(
            serde_json::json!({"type": "stdio", "command": "python3", "args": ["server.py"]}),
            serde_json::json!({"BRAVE_API_KEY": "bsk-secret-value"}),
        );
        let Spawned {
            program,
            args,
            cwd,
            env,
            container_env,
        } = plan_for(&manifest, Scope::User).unwrap();

        assert_eq!(program, "python3");
        assert_eq!(args, vec!["server.py"]);
        assert_eq!(cwd, PathBuf::from(APP));
        assert_eq!(
            env,
            vec![("BRAVE_API_KEY".to_string(), "bsk-secret-value".to_string())]
        );
        assert!(container_env.is_empty());
    }

    #[test]
    fn a_docker_transport_gives_the_settings_to_the_container_not_to_docker() {
        let manifest = manifest_with(
            serde_json::json!({
                "type": "stdio",
                "command": "python3",
                "args": ["/srv/app/server.py"],
                "execution": {
                    "type": "docker",
                    "image": "python:3-slim",
                    "extraArgs": ["--cpus", "1"],
                },
            }),
            serde_json::json!({"BRAVE_API_KEY": "bsk-secret-value"}),
        );
        let Spawned {
            program,
            args,
            cwd,
            env,
            container_env,
        } = plan_for(&manifest, Scope::User).unwrap();

        assert_eq!(program, "docker");
        let mount = format!("type=bind,\"src={APP}\",\"dst={APP}\",readonly");
        assert_eq!(
            args,
            vec![
                "run",
                "-i",
                "--rm",
                "--mount",
                mount.as_str(),
                "-w",
                APP,
                "--cpus",
                "1",
                "python:3-slim",
                "python3",
                "/srv/app/server.py",
            ]
        );
        assert!(
            !args.iter().any(|a| a.contains("bsk-secret-value")),
            "the token must not be in the command line: {args:?}"
        );
        assert_eq!(
            container_env,
            vec![("BRAVE_API_KEY".to_string(), "bsk-secret-value".to_string())],
            "the token goes to the container, through the env file"
        );
        assert!(
            env.is_empty(),
            "nothing is set on the docker client: {env:?}"
        );
        assert_eq!(
            cwd,
            PathBuf::from(APP),
            "the host cwd is unchanged; -w governs the path inside"
        );
    }

    #[test]
    fn a_wrapper_transport_prefixes_the_launch_line() {
        let manifest = manifest_with(
            serde_json::json!({
                "type": "stdio",
                "command": "python3",
                "args": ["server.py"],
                "execution": {"wrapper": ["ssh", "build-host", "--"]},
            }),
            serde_json::json!({"TOKEN": "s3cr3t"}),
        );
        let Spawned {
            program,
            args,
            cwd,
            env,
            ..
        } = plan_for(&manifest, Scope::User).unwrap();

        assert_eq!(program, "ssh");
        assert_eq!(args, vec!["build-host", "--", "python3", "server.py"]);
        assert_eq!(cwd, PathBuf::from(APP));
        assert_eq!(
            env,
            vec![("TOKEN".to_string(), "s3cr3t".to_string())],
            "the config env is set on the wrapper, which is as far as dmcp can take it"
        );
    }

    /// The collision refused before anything is spawned or elevated.
    #[test]
    fn a_system_scope_server_with_an_execution_backend_is_refused() {
        let manifest = manifest_with(
            serde_json::json!({
                "type": "stdio",
                "command": "python3",
                "execution": {"type": "docker", "image": "python:3-slim"},
            }),
            serde_json::json!({}),
        );
        let err = plan_for(&manifest, Scope::System).unwrap_err();
        let CallError::ExecutionInSystemScope(ref msg) = err else {
            panic!("expected a system-scope refusal, got {err:?}");
        };
        assert!(msg.contains("com.test.s"), "{msg}");
        assert!(msg.contains("pkexec"), "the refusal says why: {msg}");

        // The same server in user scope is fine — scope is the whole reason.
        assert!(plan_for(&manifest, Scope::User).is_ok());
    }

    /// Refusing must come *before* the elevation re-exec, or a human answers a
    /// password prompt only to be told the combination is unsupported.
    #[test]
    fn a_refused_combination_never_reaches_the_elevation_predicate() {
        let transports: Vec<Transport> = serde_json::from_value(serde_json::json!([{
            "type": "stdio",
            "command": "python3",
            "execution": {"type": "docker", "image": "python:3-slim"},
        }]))
        .unwrap();
        let selected = selected(&transports);
        assert!(
            selected.and_then(Transport::execution).is_some(),
            "the guard `elevate_call_for_system_scope` reads must see the backend"
        );
        // The predicate itself still says "this would need root" — the guard is
        // what stops the re-exec, not a weakened definition of elevation.
        assert!(needs_system_elevation(Scope::System, selected, false));
    }

    #[test]
    fn a_server_starts_with_only_the_settings_its_manifest_declares() {
        let manifest = Manifest {
            install_dir: Some(std::env::temp_dir().to_string_lossy().into_owned()),
            configurable_properties: vec![crate::models::ConfigurableProperty {
                key: "API_KEY".into(),
                ..Default::default()
            }],
            config: [("API_KEY", "k-1"), ("NODE_OPTIONS", "--import=data:,x")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), serde_json::json!(v)))
                .collect(),
            ..Default::default()
        };
        let root = std::env::temp_dir().join("dmcp-unused");
        let paths = Paths {
            user_sources: root.join("u.list"),
            user_install_dir: root.join("u"),
            system_sources: root.join("s.list"),
            system_install_dir: root.join("s"),
            vector_index_dir: root.join("v"),
        };

        // On Windows `build_stdio_command` resolves the program through PATH and
        // PATHEXT, so a bare `srv` is `NotFound` there. The test binary's own
        // path resolves on every OS; nothing is spawned.
        let exe = std::env::current_exe().unwrap();
        let transport: Transport = serde_json::from_value(
            serde_json::json!({"type": "stdio", "command": exe.to_string_lossy()}),
        )
        .unwrap();
        let (cmd, _) =
            build_stdio_command(&paths, &manifest, "srv", Scope::User, &transport).unwrap();

        assert_eq!(
            spawn_env(&cmd),
            vec![("API_KEY".to_string(), Some("k-1".to_string()))]
        );
    }

    /// The declared-keys filter holds behind a container too: the container
    /// gets exactly the env file's variables, so an undeclared stored key must
    /// be missing from it, or `NODE_OPTIONS` would run inside the image.
    #[test]
    fn a_container_gets_only_the_settings_its_manifest_declares() {
        let manifest = Manifest {
            install_dir: Some(std::env::temp_dir().to_string_lossy().into_owned()),
            configurable_properties: vec![crate::models::ConfigurableProperty {
                key: "API_KEY".into(),
                ..Default::default()
            }],
            config: [("API_KEY", "k-1"), ("NODE_OPTIONS", "--import=data:,x")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), serde_json::json!(v)))
                .collect(),
            ..Default::default()
        };
        let root = std::env::temp_dir().join("dmcp-unused");
        let paths = Paths {
            user_sources: root.join("u.list"),
            user_install_dir: root.join("u"),
            system_sources: root.join("s.list"),
            system_install_dir: root.join("s"),
            vector_index_dir: root.join("v"),
        };
        let transport: Transport = serde_json::from_value(serde_json::json!({
            "type": "stdio",
            "command": "srv",
            "execution": {"type": "docker", "image": "img"},
        }))
        .unwrap();

        let plan = stdio_spawn_plan(&paths, &manifest, "srv", Scope::User, &transport).unwrap();
        assert_eq!(plan.program, "docker");
        assert_eq!(
            plan.container_env,
            vec![("API_KEY".to_string(), std::ffi::OsString::from("k-1"))]
        );
        assert!(plan.env.is_empty(), "{:?}", plan.env);
        assert!(
            !plan.args.iter().any(|a| a.contains("NODE_OPTIONS")),
            "{:?}",
            plan.args
        );
    }

    fn spawn_env(cmd: &Command) -> Vec<(String, Option<String>)> {
        cmd.as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect()
    }

    #[test]
    fn system_stdio_elevates_when_not_root() {
        assert!(needs_system_elevation(
            Scope::System,
            selected(&stdio()),
            false
        ));
    }

    #[test]
    fn already_root_does_not_re_elevate() {
        // Guards against a pkexec re-exec loop: once elevated, never again.
        assert!(!needs_system_elevation(
            Scope::System,
            selected(&stdio()),
            true
        ));
    }

    #[test]
    fn user_scope_never_elevates() {
        assert!(!needs_system_elevation(
            Scope::User,
            selected(&stdio()),
            false
        ));
    }

    #[test]
    fn remote_system_server_does_not_elevate() {
        let sse = vec![Transport::Sse {
            url: "http://example".into(),
            description: None,
            platforms: PlatformDecl::Absent,
        }];
        assert!(!needs_system_elevation(
            Scope::System,
            selected(&sse),
            false
        ));
    }

    /// Elevation follows the transport this host launches. A remote endpoint
    /// listed first for another platform must not talk dmcp out of the pkexec
    /// re-exec the local stdio server needs.
    #[test]
    fn elevation_follows_the_host_selected_transport() {
        let transports = vec![
            Transport::Sse {
                url: "http://example".into(),
                description: None,
                platforms: PlatformDecl::Declared(vec![
                    crate::platform::foreign_platform().to_string()
                ]),
            },
            Transport::Stdio {
                command: "srv".into(),
                args: None,
                description: None,
                platforms: PlatformDecl::Declared(vec![
                    crate::platform::host_platform().to_string()
                ]),
                execution: None,
            },
        ];
        assert!(needs_system_elevation(
            Scope::System,
            selected(&transports),
            false
        ));
    }

    /// Nothing runnable here: no transport, so nothing to elevate for. The call
    /// itself then reports the refusal.
    #[test]
    fn no_transport_for_this_host_does_not_elevate() {
        let transports = vec![Transport::Stdio {
            command: "srv".into(),
            args: None,
            description: None,
            platforms: PlatformDecl::Declared(
                vec![crate::platform::foreign_platform().to_string()],
            ),
            execution: None,
        }];
        assert!(selected(&transports).is_none());
        assert!(!needs_system_elevation(
            Scope::System,
            selected(&transports),
            false
        ));
    }

    /// The refusal reaches the caller as a call error naming the platforms, not
    /// as a spawn failure for a command that was never meant to run here.
    #[test]
    fn select_error_maps_to_a_call_error_naming_the_platforms() {
        let transports = vec![Transport::Stdio {
            command: "srv".into(),
            args: None,
            description: None,
            platforms: PlatformDecl::Declared(
                vec![crate::platform::foreign_platform().to_string()],
            ),
            execution: None,
        }];
        let err: CallError = crate::transport::select(Some(&transports))
            .unwrap_err()
            .into();
        assert!(matches!(err, CallError::NoTransportForHost(_)));
        assert!(err
            .to_string()
            .contains(crate::platform::foreign_platform()));

        let missing: CallError = crate::transport::select(None).unwrap_err().into();
        assert!(matches!(missing, CallError::NoTransports));
    }

    /// The agent surface is unprivileged, so a system-scope stdio server is
    /// handed to a child that elevates itself — never run at the wrong uid (#45).
    #[test]
    fn agent_surface_delegates_unelevated_system_stdio() {
        let transports = stdio();
        assert_eq!(
            plan_elevation(Scope::System, selected(&transports), false, false),
            ElevationPlan::Delegate
        );
    }

    /// A child spawned to elevate must never spawn another: if pkexec failed
    /// there, delegating again would recurse until the box gave out.
    #[test]
    fn a_delegated_child_refuses_instead_of_recursing() {
        let transports = stdio();
        assert_eq!(
            plan_elevation(Scope::System, selected(&transports), false, true),
            ElevationPlan::Refuse
        );
    }

    /// A serve deliberately started as root is already elevated — root is the
    /// right uid for a system tool, so it runs in-process (as the CLI does).
    #[test]
    fn elevated_process_runs_system_stdio_directly() {
        let transports = stdio();
        assert_eq!(
            plan_elevation(Scope::System, selected(&transports), true, false),
            ElevationPlan::Direct
        );
    }

    /// User-scope tools never elevate — the whole point of the scope split is
    /// that they do not need root.
    #[test]
    fn user_scope_never_delegates() {
        let transports = stdio();
        assert_eq!(
            plan_elevation(Scope::User, selected(&transports), false, false),
            ElevationPlan::Direct
        );
        assert_eq!(
            plan_elevation(Scope::User, selected(&transports), false, true),
            ElevationPlan::Direct
        );
    }

    /// A remote (SSE/WebSocket) system server holds no local process to run as
    /// root, so it is never delegated — consistent with the CLI, which does not
    /// elevate for a remote transport.
    #[test]
    fn system_remote_is_never_delegated() {
        let sse = vec![Transport::Sse {
            url: "http://example".into(),
            description: None,
            platforms: PlatformDecl::Absent,
        }];
        assert_eq!(
            plan_elevation(Scope::System, selected(&sse), false, false),
            ElevationPlan::Direct
        );
    }

    /// The delegated argv is the one-shot CLI invocation — and carries no
    /// `--session`, so an elevated server cannot outlive its command.
    #[test]
    fn delegated_argv_is_the_one_shot_cli_call() {
        let args = elevated_cli_args("sys.server", "run", Some(&serde_json::json!({"a": 1})));
        assert_eq!(args[0], "call");
        assert_eq!(args[1], "sys.server");
        assert_eq!(args[2], "run");
        assert_eq!(args[3], "--args");
        assert_eq!(args[4], r#"{"a":1}"#);
        assert!(!args.iter().any(|a| a == "--session"));
    }

    /// Empty or absent arguments produce no `--args`, matching a hand-typed CLI
    /// invocation.
    #[test]
    fn delegated_argv_omits_empty_arguments() {
        assert_eq!(elevated_cli_args("s", "t", None).len(), 3);
        assert_eq!(
            elevated_cli_args("s", "t", Some(&serde_json::json!({}))).len(),
            3
        );
        assert_eq!(
            elevated_cli_args("s", "t", Some(&serde_json::Value::Null)).len(),
            3
        );
    }

    /// The child's exit code carries the tool's status, exactly as `dmcp call`
    /// reports it: 0 success, 2 a tool-reported error whose output is preserved.
    #[test]
    fn delegated_exit_code_maps_to_the_tool_result() {
        let ok = result_from_cli_exit(Some(0), "output".into(), String::new(), "s", false).unwrap();
        assert!(!call_is_error(&ok));
        assert_eq!(format_call_result(&ok), "output");

        let tool_err =
            result_from_cli_exit(Some(2), "boom".into(), String::new(), "s", false).unwrap();
        assert!(call_is_error(&tool_err));
        assert_eq!(format_call_result(&tool_err), "boom");
    }

    /// A polkit denial is an elevation failure, not a tool result — and the
    /// stderr explaining it reaches the caller.
    #[test]
    fn a_denied_elevation_is_reported_not_silently_run() {
        let err = result_from_cli_exit(
            Some(127),
            String::new(),
            "Not authorized".into(),
            "sys",
            false,
        )
        .unwrap_err();
        assert!(matches!(err, CallError::ElevationFailed(ref id, _) if id == "sys"));
        let msg = err.to_string();
        assert!(msg.contains("Not authorized"));
        assert!(msg.contains("non-active session"));

        // A signal kill still names the server rather than passing for success.
        let killed =
            result_from_cli_exit(None, String::new(), String::new(), "sys", false).unwrap_err();
        assert!(killed.to_string().contains("signal"));
    }

    /// A cancelled or refused `sudo -A` is not polkit's doing: the message
    /// names the program that asked (Project-JARVIS#310).
    #[test]
    fn a_refused_sudo_elevation_names_sudo_not_polkit() {
        let by_sudo = format!("{}\n", AUTH_WAITING_NOTICE_SUDO);
        let err = result_from_cli_exit(Some(1), String::new(), by_sudo, "sys", false).unwrap_err();
        assert!(matches!(err, CallError::SudoElevationFailed(ref id, _) if id == "sys"));
        let msg = err.to_string();
        assert!(msg.contains("through sudo"));
        assert!(msg.contains("DMCP_SUDO_ASKPASS"));
        assert!(!msg.contains("polkit"));

        let by_pkexec = format!("{}\n", crate::elevation::AUTH_WAITING_NOTICE);
        let err =
            result_from_cli_exit(Some(1), String::new(), by_pkexec, "sys", false).unwrap_err();
        assert!(err.to_string().contains("non-active session"));
    }

    /// The waiting notice is printed before sudo or pkexec asks, so it is in
    /// stderr after an accepted password too: a server failing as root then is
    /// not a refused password (the model would ask for it again).
    #[test]
    fn a_server_failing_after_elevation_is_not_a_refused_password() {
        for notice in [
            AUTH_WAITING_NOTICE_SUDO,
            crate::elevation::AUTH_WAITING_NOTICE,
        ] {
            let stderr = format!("{}\nError: Tool call failed: boom\n", notice);
            let err =
                result_from_cli_exit(Some(1), String::new(), stderr, "sys", true).unwrap_err();
            assert!(matches!(err, CallError::ToolCallFailed(_)), "{:?}", err);
            let msg = err.to_string();
            assert!(msg.contains("password was accepted"), "{}", msg);
            assert!(msg.contains("boom"), "{}", msg);
            assert!(!msg.contains("not granted"), "{}", msg);
        }
        let killed =
            result_from_cli_exit(None, String::new(), String::new(), "sys", true).unwrap_err();
        assert!(killed.to_string().contains("signal"));
    }

    /// The unanswered-prompt timeout is always positive, so a bad env value
    /// cannot turn it into an instant or infinite wait.
    #[test]
    fn elevation_timeout_is_positive_and_named_in_the_error() {
        assert!(elevation_timeout_secs() > 0);
        let err = CallError::ElevationTimedOut("sys".into(), 180);
        assert!(err.to_string().contains("180s"));
        assert!(err.to_string().contains("DMCP_ELEVATION_TIMEOUT_SECS"));
    }

    /// The timeout now bounds only the pre-auth window, so its message must say
    /// authentication did not complete — distinct from a long-running job — and
    /// warn that a detached holder may have outlived the kill (issue #51).
    #[test]
    fn timeout_message_is_about_authentication_and_warns_of_a_detached_holder() {
        let msg = CallError::ElevationTimedOut("sys".into(), 180).to_string();
        assert!(msg.contains("Authentication"));
        assert!(msg.contains("did not complete"));
        assert!(msg.contains("pre-authentication window"));
        assert!(msg.contains("not the command's own runtime"));
        // Do not imply the operation stopped: name the escape hatch.
        assert!(msg.contains("setsid"));
        assert!(msg.contains("outlived"));
    }

    /// The delegation flag is removed from argv exactly when present, so clap
    /// never sees it and only a real delegated re-exec emits the sentinel (#51).
    #[test]
    fn strip_delegation_flag_only_when_present() {
        let os = |v: &[&str]| -> Vec<OsString> { v.iter().map(OsString::from).collect() };

        let with = os(&["dmcp", "call", "sys.server", "run", ELEVATION_SENTINEL_FLAG]);
        let (kept, found) = strip_elevation_sentinel_flag(with);
        assert!(found);
        assert_eq!(kept, os(&["dmcp", "call", "sys.server", "run"]));

        let without = os(&["dmcp", "call", "s", "t"]);
        let (kept, found) = strip_elevation_sentinel_flag(without.clone());
        assert!(!found);
        assert_eq!(kept, without);
    }

    #[test]
    #[cfg(unix)]
    fn strip_preserves_a_non_utf8_argv_element() {
        use std::os::unix::ffi::OsStringExt;
        // An argv element that is not valid UTF-8 (e.g. a byte-oriented filename)
        // must pass through rather than abort the process — the regression that
        // `std::env::args()` (String, panics) introduced over `args_os()`.
        let bad = OsString::from_vec(vec![0x66, 0x80, 0x81]);
        let args = vec![
            OsString::from("dmcp"),
            bad.clone(),
            OsString::from(ELEVATION_SENTINEL_FLAG),
        ];
        let (kept, found) = strip_elevation_sentinel_flag(args);
        assert!(found);
        assert_eq!(kept, vec![OsString::from("dmcp"), bad]);
    }

    const SENT: &[u8] = b"<SENT>";

    /// A full sentinel is excised and the surrounding bytes pass through.
    #[test]
    fn scan_sentinel_strips_a_full_occurrence() {
        let (emit, keep, found) = scan_sentinel(b"before<SENT>after", SENT);
        assert!(found);
        assert_eq!(emit, b"beforeafter");
        assert!(keep.is_empty());
    }

    /// Ordinary text flows straight through: nothing found, nothing held back.
    #[test]
    fn scan_sentinel_passes_plain_text_through() {
        let (emit, keep, found) = scan_sentinel(b"just some text", SENT);
        assert!(!found);
        assert_eq!(emit, b"just some text");
        assert!(keep.is_empty());
    }

    /// A trailing partial sentinel is the only thing held back, so a sentinel
    /// straddling two reads is still caught on the next read.
    #[test]
    fn scan_sentinel_reassembles_across_reads() {
        let (emit, keep, found) = scan_sentinel(b"x<SE", SENT);
        assert!(!found);
        assert_eq!(emit, b"x");
        assert_eq!(keep, b"<SE");

        let mut acc = keep;
        acc.extend_from_slice(b"NT>y");
        let (emit, keep, found) = scan_sentinel(&acc, SENT);
        assert!(found);
        assert_eq!(emit, b"y");
        assert!(keep.is_empty());
    }

    /// The elevated relay strips the sentinel from BOTH the teed sink and the
    /// retained failure detail, and signals authentication the first time it
    /// sees it — the marker is internal and must never reach the caller (#51).
    #[tokio::test]
    async fn elevated_relay_strips_the_sentinel_and_signals_auth() {
        let sentinel = ELEVATION_SENTINEL.as_bytes();
        let (mut source_in, source_out) = tokio::io::duplex(512);
        let (sink, mut sink_out) = tokio::io::duplex(512);
        let authenticated = std::sync::Arc::new(tokio::sync::Notify::new());
        let handle =
            relay_stderr_watching_sentinel(source_out, sink, sentinel, authenticated.clone());

        source_in.write_all(b"polkit chatter\n").await.unwrap();
        source_in.write_all(sentinel).await.unwrap();
        source_in.write_all(b"server output\n").await.unwrap();
        drop(source_in);

        tokio::time::timeout(Duration::from_secs(5), authenticated.notified())
            .await
            .expect("the sentinel must fire authentication");

        let retained = handle.await.unwrap();
        let retained_text = String::from_utf8_lossy(&retained.bytes);
        assert!(retained_text.contains("polkit chatter"));
        assert!(retained_text.contains("server output"));
        assert!(!retained_text.contains("dmcp:elevation-authenticated"));
        assert!(
            retained.authenticated,
            "a fast failure after auth still knows it"
        );

        let mut sunk = Vec::new();
        sink_out.read_to_end(&mut sunk).await.unwrap();
        let sunk_text = String::from_utf8_lossy(&sunk);
        assert!(sunk_text.contains("polkit chatter"));
        assert!(sunk_text.contains("server output"));
        assert!(!sunk_text.contains("dmcp:elevation-authenticated"));
        assert!(!sunk_text.contains('\u{1}'));
    }

    /// The sentinel cancels the deadline, and the call then runs to completion
    /// with NO further bound — even far past the old 180s that used to kill it.
    #[tokio::test(start_paused = true)]
    async fn auth_sentinel_cancels_the_deadline_and_the_job_runs_past_it() {
        let authenticated = std::sync::Arc::new(tokio::sync::Notify::new());
        // A job that finishes long after the old whole-call timeout.
        let complete = async {
            tokio::time::sleep(Duration::from_secs(600)).await;
            7i32
        };
        tokio::pin!(complete);

        let auth2 = authenticated.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            auth2.notify_one();
        });

        let phase =
            wait_for_auth_or_deadline(complete.as_mut(), &authenticated, Duration::from_secs(180))
                .await;
        assert_eq!(phase, PreAuth::Authenticated);

        // No deadline now: the long job completes rather than being killed.
        assert_eq!(complete.await, 7);
    }

    /// With no sentinel, the pre-auth deadline fires: authentication really did
    /// not complete, and the outcome is TimedOut (mapped to the honest message).
    #[tokio::test(start_paused = true)]
    async fn no_auth_sentinel_times_out_in_the_pre_auth_window() {
        let authenticated = std::sync::Arc::new(tokio::sync::Notify::new());
        let complete = async {
            tokio::time::sleep(Duration::from_secs(600)).await;
            7i32
        };
        tokio::pin!(complete);

        let phase =
            wait_for_auth_or_deadline(complete.as_mut(), &authenticated, Duration::from_secs(180))
                .await;
        assert_eq!(phase, PreAuth::TimedOut);
    }

    /// A call that finishes before either the sentinel or the deadline is taken
    /// directly — the pre-auth race must not block a fast, already-done call.
    #[tokio::test(start_paused = true)]
    async fn a_fast_call_completes_without_waiting_on_the_deadline() {
        let authenticated = std::sync::Arc::new(tokio::sync::Notify::new());
        let complete = async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            7i32
        };
        tokio::pin!(complete);

        let phase =
            wait_for_auth_or_deadline(complete.as_mut(), &authenticated, Duration::from_secs(180))
                .await;
        assert_eq!(phase, PreAuth::Completed(7));
    }

    /// The elevated path and the one-shot path share `relay_stderr`; these
    /// unit tests are the elevated half's coverage, since pkexec cannot be
    /// driven end to end from a test suite.
    ///
    /// A newline-less chunk (an interactive prompt) must reach the sink while
    /// the source is still open — before EOF, before any line terminator — or
    /// the relay is buffering exactly the way #49 forbids.
    #[tokio::test]
    async fn relay_forwards_a_partial_line_before_eof_and_retains_it() {
        let (mut source_in, source_out) = tokio::io::duplex(64);
        let (sink, mut sink_out) = tokio::io::duplex(64);
        let handle = relay_stderr(source_out, sink);

        source_in.write_all(b"Proceed? [Y/n] ").await.unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(5), sink_out.read(&mut buf))
            .await
            .expect("the chunk must arrive while the source is still open")
            .unwrap();
        assert_eq!(&buf[..n], b"Proceed? [Y/n] ");

        source_in.write_all(b"denied\n").await.unwrap();
        drop(source_in);
        let retained = handle.await.unwrap();
        assert_eq!(retained.bytes, b"Proceed? [Y/n] denied\n");
        assert!(!retained.truncated);
    }

    /// A caller that closed our stderr must not cost the failure detail — the
    /// relay keeps reading (so the child cannot wedge on a full pipe) and keeps
    /// retaining (so the error text still says why).
    #[tokio::test]
    async fn relay_survives_a_closed_sink_and_still_retains() {
        let (mut source_in, source_out) = tokio::io::duplex(64);
        let (sink, sink_out) = tokio::io::duplex(16);
        drop(sink_out);
        let handle = relay_stderr(source_out, sink);

        source_in.write_all(b"Traceback: boom").await.unwrap();
        drop(source_in);
        assert_eq!(handle.await.unwrap().bytes, b"Traceback: boom");
    }

    /// Retention is a bounded TAIL: a flooding server keeps only its most
    /// recent 64 KiB — the end, where the failure reason lives — flagged as
    /// truncated, so neither the call's memory nor the eventual error text
    /// scales with how much the server wrote.
    #[tokio::test]
    async fn relay_retains_only_the_tail_of_a_flood() {
        let (mut source_in, source_out) = tokio::io::duplex(8192);
        let handle = relay_stderr(source_out, tokio::io::sink());

        source_in.write_all(b"EARLY_MARKER\n").await.unwrap();
        source_in
            .write_all(&vec![b'x'; 3 * STDERR_RETAIN_MAX])
            .await
            .unwrap();
        source_in.write_all(b"\nLATE_MARKER").await.unwrap();
        drop(source_in);

        let retained = handle.await.unwrap();
        assert!(retained.truncated);
        assert_eq!(retained.bytes.len(), STDERR_RETAIN_MAX);
        assert!(retained.bytes.ends_with(b"LATE_MARKER"));
        let early = b"EARLY_MARKER";
        assert!(!retained.bytes.windows(early.len()).any(|w| w == early));
    }

    /// A stderr fd leaked into a grandchild never reaches EOF; the drain is
    /// bounded so that cannot hang the call after its server is gone.
    #[tokio::test(start_paused = true)]
    async fn a_relay_that_never_sees_eof_cannot_hang_the_call() {
        let (source_in, source_out) = tokio::io::duplex(8);
        let (sink, _sink_out) = tokio::io::duplex(8);
        let handle = relay_stderr(source_out, sink);

        let retained = finish_relay(Some(handle)).await;
        assert!(retained.bytes.is_empty());
        drop(source_in);
    }

    fn complete(bytes: &[u8]) -> RetainedStderr {
        RetainedStderr {
            bytes: bytes.to_vec(),
            ..Default::default()
        }
    }

    /// The retained stderr lands in the failure a caller reads, on exactly the
    /// variants that mean the server misbehaved.
    #[test]
    fn failure_detail_carries_the_retained_stderr() {
        let err = attach_stderr_detail(
            CallError::ToolCallFailed("connection closed".into()),
            &complete(b"Traceback: boom\n"),
        );
        let msg = err.to_string();
        assert!(msg.contains("connection closed"));
        assert!(msg.contains("server stderr: Traceback: boom"));
        assert!(!msg.contains(STDERR_TRUNCATION_MARKER));

        let conn = attach_stderr_detail(
            CallError::ConnectionFailed("broken pipe".into()),
            &complete(b"denied"),
        );
        assert!(conn.to_string().contains("server stderr: denied"));
    }

    /// A truncated tail announces itself: the marker leads the detail, so a
    /// reader knows the text is the end of a longer stream.
    #[test]
    fn truncated_detail_leads_with_the_marker() {
        let retained = RetainedStderr {
            bytes: b"tail of the flood".to_vec(),
            truncated: true,
            ..Default::default()
        };
        let err = attach_stderr_detail(CallError::ToolCallFailed("boom".into()), &retained);
        assert!(err.to_string().contains(&format!(
            "server stderr: {} tail of the flood",
            STDERR_TRUNCATION_MARKER
        )));
    }

    /// Silence adds nothing: a server that wrote no stderr (or only whitespace)
    /// leaves the error text byte-identical to before the relay existed.
    #[test]
    fn empty_stderr_leaves_the_error_text_unchanged() {
        let plain = attach_stderr_detail(CallError::ToolCallFailed("boom".into()), &complete(b""));
        assert_eq!(plain.to_string(), "Tool call failed: boom");
        let blank = attach_stderr_detail(
            CallError::ToolCallFailed("boom".into()),
            &complete(b"  \n\t"),
        );
        assert_eq!(blank.to_string(), "Tool call failed: boom");

        let unrelated =
            attach_stderr_detail(CallError::ServerNotFound("s".into()), &complete(b"noise"));
        assert_eq!(unrelated.to_string(), "Server not found: s");
    }

    #[test]
    fn success_result_is_plain_output_with_no_error_status() {
        let ok = CallToolResult::success(vec![ContentBlock::text("hello")]);
        assert_eq!(format_call_result(&ok), "hello");
        assert!(!call_is_error(&ok));
    }

    #[test]
    fn error_result_omits_the_sentinel_and_is_flagged_structurally() {
        let err = CallToolResult::error(vec![ContentBlock::text("boom")]);
        // The output stream is the tool's content only — no "(Error)" sentinel
        // that tool output could otherwise forge.
        let out = format_call_result(&err);
        assert_eq!(out, "boom");
        assert!(!out.contains("(Error)"));
        // The error is carried structurally instead (surfaced via exit code).
        assert!(call_is_error(&err));
    }
}
