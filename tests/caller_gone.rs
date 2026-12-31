//! A call whose caller stops reading its result stops its server, and so
//! does killing the dmcp that runs it.
//!
//! dispatch kills a task by killing dmcp's process group, which never reaches
//! the server (rmcp gives it a group of its own) and never reaches the root
//! half of an elevated call at all. What the caller's going away does reach is
//! dmcp's stdout: nothing reads it any more. These drive the real `dmcp call`
//! against `block_forever` in `tests/fixtures/fake_logging_server.py`, which
//! neither answers nor reads stdin, so only dmcp's own shutdown can end it.
//!
//! Every test skips when `python3` is not on PATH.

#![cfg(unix)]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const ID: &str = "com.test.blocking";

fn python3_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if f() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct TestEnv {
    root: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("dmcp-caller-gone-it-{}-{}", std::process::id(), n));
        let dir = root.join("user/installed").join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(root.join("system/installed")).unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_logging_server.py");
        let manifest = serde_json::json!({
            "id": ID,
            "name": ID,
            "version": "0.1.0",
            "transports": [{
                "type": "stdio",
                "command": "python3",
                "args": [fixture.to_string_lossy()],
            }],
            "installDir": dir.to_string_lossy(),
        });
        let manifest_path = dir.join("manifest.json");
        std::fs::write(&manifest_path, manifest.to_string()).unwrap();
        let index = serde_json::json!({
            "servers": { ID: { "location": manifest_path.to_string_lossy(), "keywords": [] } }
        });
        std::fs::write(root.join("user/installed/index.json"), index.to_string()).unwrap();
        TestEnv { root }
    }

    fn call(&self, stdout: Stdio) -> Child {
        Command::new(env!("CARGO_BIN_EXE_dmcp"))
            .args(["call", ID, "block_forever"])
            .env("MCP_USER_INSTALL_DIR", self.root.join("user/installed"))
            .env("MCP_SYSTEM_INSTALL_DIR", self.root.join("system/installed"))
            .env("MCP_USER_SOURCES_PATH", self.root.join("user/sources.list"))
            .env(
                "MCP_SYSTEM_SOURCES_PATH",
                self.root.join("system/sources.list"),
            )
            .env("MCP_VECTOR_INDEX_DIR", self.root.join("vector"))
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn dmcp call")
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn tail_into(pipe: impl Read + Send + 'static) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sink = buf.clone();
    std::thread::spawn(move || {
        let mut pipe = pipe;
        let mut chunk = [0u8; 1024];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => sink.lock().unwrap().extend_from_slice(&chunk[..n]),
            }
        }
    });
    buf
}

fn lossy(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    String::from_utf8_lossy(&buf.lock().unwrap()).to_string()
}

/// The pid `block_forever` reports once the call is under way.
fn server_pid(child: &mut Child, stderr: &Arc<Mutex<Vec<u8>>>) -> u32 {
    let mut pid = None;
    wait_until(Duration::from_secs(20), || {
        pid = lossy(stderr)
            .split("BLOCKING pid=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|p| p.parse().ok());
        pid.is_some()
    });
    match pid {
        Some(pid) => pid,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the server never reached the call: {:?}", lossy(stderr));
        }
    }
}

/// A process that has exited, reaped or not yet, no longer runs.
fn running(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{}/stat", pid)) {
        Ok(stat) => !matches!(
            stat.rsplit(')')
                .next()
                .and_then(|s| s.split_whitespace().next()),
            Some("Z") | Some("X")
        ),
        Err(_) => false,
    }
}

fn stop(child: &mut Child, pid: u32) {
    let _ = child.kill();
    let _ = child.wait();
    let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
}

#[test]
fn a_call_whose_caller_stops_reading_stops_its_server() {
    if !python3_available() {
        eprintln!("skipping: python3 not found");
        return;
    }
    let env = TestEnv::new();
    let mut child = env.call(Stdio::piped());
    let stderr = tail_into(child.stderr.take().unwrap());
    let pid = server_pid(&mut child, &stderr);
    assert!(running(pid));

    drop(child.stdout.take());

    let mut status = None;
    let exited = wait_until(Duration::from_secs(15), || {
        status = child.try_wait().unwrap();
        status.is_some()
    });
    if !exited {
        stop(&mut child, pid);
        panic!("dmcp kept waiting for a call nobody reads");
    }
    assert!(!status.unwrap().success());
    assert!(
        wait_until(Duration::from_secs(5), || !running(pid)),
        "dmcp exited and left its server running"
    );
    assert!(
        wait_until(Duration::from_secs(5), || lossy(&stderr)
            .contains("stopped reading its result")),
        "dmcp did not say why the call ended: {:?}",
        lossy(&stderr)
    );
}

#[test]
fn a_call_still_read_keeps_running() {
    if !python3_available() {
        eprintln!("skipping: python3 not found");
        return;
    }
    let env = TestEnv::new();
    let mut child = env.call(Stdio::piped());
    let stderr = tail_into(child.stderr.take().unwrap());
    let pid = server_pid(&mut child, &stderr);

    std::thread::sleep(Duration::from_secs(2));
    let still = child.try_wait().unwrap().is_none() && running(pid);
    stop(&mut child, pid);
    assert!(still, "a call with a reader ended by itself");
}

#[test]
fn a_call_writing_to_dev_null_keeps_running() {
    if !python3_available() {
        eprintln!("skipping: python3 not found");
        return;
    }
    let env = TestEnv::new();
    let mut child = env.call(Stdio::null());
    let stderr = tail_into(child.stderr.take().unwrap());
    let pid = server_pid(&mut child, &stderr);

    std::thread::sleep(Duration::from_secs(2));
    let still = child.try_wait().unwrap().is_none() && running(pid);
    stop(&mut child, pid);
    assert!(
        still,
        "output sent to /dev/null was taken for a caller that left"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_server_whose_dmcp_is_killed_is_stopped() {
    if !python3_available() {
        eprintln!("skipping: python3 not found");
        return;
    }
    let env = TestEnv::new();
    let mut child = env.call(Stdio::piped());
    let stderr = tail_into(child.stderr.take().unwrap());
    let _stdout = child.stdout.take();
    let pid = server_pid(&mut child, &stderr);

    let _ = child.kill();
    let _ = child.wait();
    let stopped = wait_until(Duration::from_secs(5), || !running(pid));
    if !stopped {
        stop(&mut child, pid);
    }
    assert!(stopped, "the server outlived the dmcp that was killed");
}
