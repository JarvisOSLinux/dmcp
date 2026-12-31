//! `dmcp count` reads the registry documents and nothing else.
//!
//! It used to list the servers, and a listing fetches the manifest of every
//! entry that names no transport, one after another: on 2026-12-30 that was
//! every entry of both sources, 88 manifests and 42 s for a number. This serves
//! a registry from a loopback HTTP server that records each path it is asked
//! for, and runs the real binary against it.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

/// A loopback server: its base URL, the registry document it serves (set after
/// the URL is known, so entries can point at it), and the paths it was asked for.
#[allow(clippy::type_complexity)]
fn serve() -> (String, Arc<Mutex<String>>, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let document = Arc::new(Mutex::new(String::new()));
    let registry = document.clone();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = asked.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                    break;
                }
            }
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            seen.lock().unwrap().push(path.clone());
            let body = if path == "/registry.json" {
                registry.lock().unwrap().clone()
            } else {
                r#"{"transports": [{"type": "stdio", "command": "x"}]}"#.to_string()
            };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        }
    });
    (base, document, asked)
}

fn sandbox(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("dmcp-count-it-{}-{}", std::process::id(), name));
    std::fs::create_dir_all(root.join("user/installed")).unwrap();
    std::fs::create_dir_all(root.join("system/installed")).unwrap();
    root
}

fn count(root: &Path, sources: &str) -> serde_json::Value {
    std::fs::write(root.join("user/sources.list"), sources).unwrap();
    std::fs::write(root.join("system/sources.list"), "").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_dmcp"))
        .args(["count", "--json"])
        .env("MCP_USER_INSTALL_DIR", root.join("user/installed"))
        .env("MCP_SYSTEM_INSTALL_DIR", root.join("system/installed"))
        .env("MCP_USER_SOURCES_PATH", root.join("user/sources.list"))
        .env("MCP_SYSTEM_SOURCES_PATH", root.join("system/sources.list"))
        .env("MCP_VECTOR_INDEX_DIR", root.join("vector"))
        .output()
        .expect("run dmcp count");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn a_count_fetches_no_manifest() {
    let (base, document, asked) = serve();
    let entries: serde_json::Map<String, serde_json::Value> = (0..5)
        .map(|i| {
            (
                format!("com.example.s{i}"),
                serde_json::json!({
                    "id": format!("com.example.s{i}"),
                    "name": "S",
                    "manifest": format!("{base}/m/{i}.json"),
                }),
            )
        })
        .collect();
    *document.lock().unwrap() = serde_json::json!({"servers": entries}).to_string();
    let root = sandbox("manifests");
    let counted = count(&root, &format!("{base}/registry.json\n"));
    let _ = std::fs::remove_dir_all(&root);

    assert_eq!(counted["registry"], 5);
    let asked = asked.lock().unwrap().clone();
    assert_eq!(
        asked,
        vec!["/registry.json".to_string()],
        "asked for {asked:?}"
    );
}

#[test]
fn every_source_is_counted_and_one_that_is_down_counts_nothing() {
    let (base, document, _asked) = serve();
    *document.lock().unwrap() =
        serde_json::json!({"servers": [{"id": "a"}, {"id": "b"}]}).to_string();
    let root = sandbox("sources");
    let counted = count(
        &root,
        &format!("{base}/registry.json\nhttp://127.0.0.1:9/registry.json\n{base}/registry.json\n"),
    );
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(counted["registry"], 4);
}
