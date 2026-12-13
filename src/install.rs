//! Install and uninstall MCP servers.

use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

use crate::discovery;
use crate::elevation::{remove_dir_elevated, write_file_elevated};
use crate::manifest_io::{create_install_dir, write_manifest_atomic, Readers};
use crate::paths::Paths;
use crate::setup;
use crate::sources::list_sources;

/// Install a server from registry by id.
/// When server_override is Some, uses it instead of fetching (avoids double fetch when main already fetched for scope resolution).
/// When run_setup is true and the server has a setupScript, runs it after writing the manifest.
/// When ignore_platform is true, install even though the registry does not vouch
/// for this host (`--ignore-platform`).
pub fn install(
    paths: &Paths,
    id: &str,
    scope: crate::discovery::Scope,
    server_override: Option<serde_json::Value>,
    run_setup: bool,
    ignore_platform: bool,
) -> Result<(), InstallError> {
    let server = match server_override {
        Some(s) => s,
        None => fetch_server_from_registry(paths, id)?,
    };

    // The platform gate sits ahead of every side effect: the wipe-and-recreate
    // below would destroy a working install, and a clone or setup script on an
    // unvetted host runs code the registry never checked there.
    if !ignore_platform {
        if let Some(refusal) = crate::platform::check_host(&server) {
            return Err(InstallError::PlatformUnsupported(refusal));
        }
    }
    // Also ahead of the wipe below. Features first: a manifest written for a
    // newer dmcp may also fail to load here, and "update dmcp" is the useful
    // answer. `--ignore-platform` does not reach past this one.
    if let Some(unmet) = crate::features::unmet_in(&server) {
        return Err(InstallError::UnmetFeatures(unmet));
    }
    // A manifest dmcp cannot load would replace a working install with one that
    // is invisible to every later command.
    if let Some(e) = crate::models::Manifest::load_error(&server) {
        return Err(InstallError::InvalidManifest(e));
    }

    let install_dir = match scope {
        crate::discovery::Scope::User => paths.user_install_dir().join(id),
        crate::discovery::Scope::System => paths.system_install_dir().join(id),
    };
    let readers = Readers::for_scope(scope);

    // Clear any stale files from a previous failed install so that
    // copy_dir_all never hits EACCES on read-only remnants.
    let _ = std::fs::remove_dir_all(&install_dir);
    create_install_dir(&install_dir, readers).map_err(InstallError::CreateDir)?;

    let transports = server
        .get("transports")
        .and_then(|t| t.as_array())
        .ok_or(InstallError::InvalidRegistry)?;

    let first_transport = transports.first().ok_or(InstallError::InvalidRegistry)?;
    // Whether there is a repo to clone depends on the transport this host would
    // actually launch: a manifest may pair a stdio launch line for one platform
    // with a remote endpoint for another. When no transport is declared for this
    // host the first entry still decides, exactly as before — refusing an
    // unvouched host is the platform gate's job above, not this line's.
    let selected_transport = crate::transport::select_json(transports).unwrap_or(first_transport);
    let transport_type = selected_transport
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("");

    if transport_type == "stdio" {
        install_stdio(&server, &install_dir)?;
    } else if transport_type == "sse" || transport_type == "websocket" {
        // Remote: just write manifest
    } else {
        return Err(InstallError::UnsupportedTransport);
    }

    // Build manifest
    let mut manifest = server.clone();
    manifest["installDir"] = serde_json::Value::String(install_dir.to_string_lossy().to_string());
    // Record the tier the trust gate resolved, not whatever the merge left:
    // the registry entry is authoritative for by-id installs, the absent case
    // normalizes to "community" (same default the gate itself applies), and
    // clients scaling behavior by tier get one deliberate contract instead of
    // a merge accident. Install-time snapshot by design — a later promotion
    // or revocation reaches this file only through an applied update.
    manifest["trustStatus"] = serde_json::Value::String(trust_status(&server).to_string());
    if manifest.get("config").is_none() {
        manifest["config"] = serde_json::json!({});
    }

    let manifest_path = install_dir.join("manifest.json");
    let mut setup_failure: Option<String> = None;

    if run_setup {
        // Written before the script runs, as `connect` does: the registry's
        // setup template for remote servers reads ./manifest.json, and finding
        // none failed hello-sse on every install and update. It is written
        // again below with the setup's outcome.
        let output = serde_json::to_string_pretty(&manifest).map_err(InstallError::Serialize)?;
        write_manifest_atomic(&manifest_path, output.as_bytes(), readers)
            .map_err(InstallError::WriteManifest)?;
        // --- setupScript delivery from registry ---
        // The script lives in the registry repo (servers/<id>/setup.sh, or
        // setup.ps1 on Windows), not in the cloned server repo.
        // fetch_server_from_registry set the URL when the matching integrity
        // hash is present; we download, verify, and write it here so the
        // run_setup block below finds it locally.
        let spec = host_setup_script(crate::platform::host_platform());
        let (script_delivered, deliver_label) =
            match deliver_setup_script(&server, &install_dir, spec) {
                DeliverStatus::Downloaded => (true, "ok".to_string()),
                s => (false, s.label()),
            };
        if script_delivered {
            manifest[spec.manifest_key] = serde_json::json!(spec.file_name);
        }

        // --- run setup script ---
        if let Some(setup_script_ref) = crate::setup::script_for_host(
            crate::platform::host_platform(),
            manifest
                .get(WINDOWS_SETUP.manifest_key)
                .and_then(|v| v.as_str()),
            manifest
                .get(POSIX_SETUP.manifest_key)
                .and_then(|v| v.as_str()),
        ) {
            // Clone to owned String to end the immutable borrow on `manifest`
            // before the mutable index assignments below.
            let setup_script = setup_script_ref.to_string();
            let config = manifest
                .get("config")
                .and_then(|c| c.as_object())
                .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            match setup::run_setup(&setup_script, &install_dir, &config) {
                Ok(()) => {
                    manifest["setupScriptStatus"] = serde_json::json!("ok");
                    manifest["setupScriptPath"] =
                        serde_json::json!(install_dir.join(&setup_script).to_string_lossy());
                    manifest["setupScriptRunAt"] = serde_json::Value::String(rfc3339_now());
                    manifest["setupScriptVersion"] = manifest
                        .get("setupScriptVersion")
                        .cloned()
                        .unwrap_or(serde_json::json!("1.0.0"));
                }
                Err(e) => {
                    manifest["setupScriptStatus"] = serde_json::json!(format!("failed: {}", e));
                    setup_failure = Some(e.to_string());
                }
            }
            // The manifest and index are still written on setup failure so the
            // install is retryable via `dmcp setup`, but the failure is returned
            // below: a server whose setup did not run is usually unlaunchable
            // (missing venv, missing deps), and reporting success would hand the
            // caller a broken install that only fails later at connect time.
        } else {
            manifest["setupScriptStatus"] = serde_json::json!(deliver_label);
        }
    }

    let output = serde_json::to_string_pretty(&manifest).map_err(InstallError::Serialize)?;
    write_manifest_atomic(&manifest_path, output.as_bytes(), readers)
        .map_err(InstallError::WriteManifest)?;

    // Update index with keywords
    let keywords: Vec<String> = manifest
        .get("keywords")
        .and_then(|k| k.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    update_index_add(paths, id, &manifest_path, scope, &keywords)?;

    if let Some(detail) = setup_failure {
        return Err(InstallError::SetupFailed(format!(
            "{} (the server is installed but likely unlaunchable; \
             fix the cause and re-run `dmcp setup {}`)",
            detail, id
        )));
    }

    Ok(())
}

/// Install a git repository as an MCP server.
///
/// Clones the git repository and creates a minimal MCP server manifest
/// if one doesn't exist in the repo. Trust status is "unknown" since
/// no registry reviewed this server.
pub fn install_git_repo(
    paths: &Paths,
    url: &str,
    scope: crate::discovery::Scope,
    run_setup: bool,
    ignore_platform: bool,
    server_id: String,
) -> Result<(), InstallError> {
    // Git SSH URLs need special handling - we can't fetch a manifest via HTTP
    // So we clone the repo directly and create a minimal manifest

    let install_dir = match scope {
        crate::discovery::Scope::User => paths.user_install_dir().join(&server_id),
        crate::discovery::Scope::System => paths.system_install_dir().join(&server_id),
    };
    let readers = Readers::for_scope(scope);

    // Clone the repo first; the platform gate reads the manifest found inside it,
    // and a gate that runs before the clone has nothing to read.
    let temp = temp_clone_dir();
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).map_err(InstallError::CreateDir)?;

    let temp_str = temp.to_str().ok_or(InstallError::InvalidRegistry)?;

    // Clone with --depth 1 for speed
    let status = Command::new("git")
        .args(["clone", "--depth", "1", url, temp_str])
        .status()
        .map_err(InstallError::GitFailed)?;

    if !status.success() {
        return Err(InstallError::GitFailed(std::io::Error::other(
            "git clone failed",
        )));
    }

    // Try to find and read a manifest from the repo
    let manifest = try_read_manifest_from_repo(&temp)?;
    let had_manifest = manifest.is_some();

    // The platform gate: a manifest the repo ships may declare the platforms
    // it was vetted on. Refuse before any install side effect. A repo with no
    // manifest declares nothing and stays unrestricted.
    if !ignore_platform {
        if let Some(ref m) = manifest {
            if let Some(refusal) = crate::platform::check_host(m) {
                std::fs::remove_dir_all(&temp).ok();
                return Err(InstallError::PlatformUnsupported(refusal));
            }
        }
    }

    let mut manifest = manifest.unwrap_or_else(|| {
        // Create minimal manifest if none found
        serde_json::json!({
            "id": server_id.clone(),
            "name": server_id,
            "version": "1.0.0",
            "scope": "user",
            "transports": [{"type": "stdio", "command": "server.py"}],
            "installDir": install_dir.to_string_lossy(),
            "trustStatus": "unknown",
            "config": {}
        })
    });

    // Ensure we have an id
    if manifest.get("id").is_none() {
        manifest["id"] = serde_json::Value::String(server_id.clone());
    }
    if manifest.get("name").is_none() {
        manifest["name"] = serde_json::Value::String(server_id.clone());
    }

    let install_dir = match scope {
        crate::discovery::Scope::User => paths.user_install_dir().join(&server_id),
        crate::discovery::Scope::System => paths.system_install_dir().join(&server_id),
    };

    // Clear any stale files
    let _ = std::fs::remove_dir_all(&install_dir);
    create_install_dir(&install_dir, readers).map_err(InstallError::CreateDir)?;

    // Copy the repo's server tree: the whole clone when it shipped a
    // manifest, else the directory holding the entry point.
    let tree = find_install_tree(&temp, had_manifest);
    copy_dir_all(&tree, &install_dir).map_err(InstallError::CopyFailed)?;

    std::fs::remove_dir_all(&temp).ok();

    // Build manifest
    manifest["installDir"] = serde_json::Value::String(install_dir.to_string_lossy().to_string());
    manifest["trustStatus"] = serde_json::Value::String("unknown".to_string());
    if manifest.get("config").is_none() {
        manifest["config"] = serde_json::json!({});
    }

    let manifest_path = install_dir.join("manifest.json");
    let output = serde_json::to_string_pretty(&manifest).map_err(InstallError::Serialize)?;
    write_manifest_atomic(&manifest_path, output.as_bytes(), readers)
        .map_err(InstallError::WriteManifest)?;

    // Run the setup script the manifest declares for this host, through the
    // same selector every other install path uses (camelCase keys: a repo
    // shipping "setupScript" must not be skipped because a snake_case read
    // found nothing).
    if run_setup {
        if let Some(setup_script_ref) = crate::setup::script_for_host(
            crate::platform::host_platform(),
            manifest.get("setupScriptWindows").and_then(|v| v.as_str()),
            manifest.get("setupScript").and_then(|v| v.as_str()),
        ) {
            let setup_script = setup_script_ref.to_string();
            let config: std::collections::HashMap<String, serde_json::Value> = manifest
                .get("config")
                .and_then(|c| c.as_object())
                .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            match setup::run_setup(&setup_script, &install_dir, &config) {
                Ok(()) => {
                    manifest["setupScriptStatus"] = serde_json::json!("ok");
                    manifest["setupScriptPath"] =
                        serde_json::json!(install_dir.join(&setup_script).to_string_lossy());
                    manifest["setupScriptRunAt"] = serde_json::Value::String(rfc3339_now());
                }
                Err(e) => {
                    manifest["setupScriptStatus"] = serde_json::json!(format!("failed: {}", e));
                    let detail = e.to_string();
                    let output =
                        serde_json::to_string_pretty(&manifest).map_err(InstallError::Serialize)?;
                    write_manifest_atomic(&manifest_path, output.as_bytes(), readers)
                        .map_err(InstallError::WriteManifest)?;
                    return Err(InstallError::SetupFailed(format!(
                        "{} (the server is installed but likely unlaunchable; \
                         fix the cause and re-run `dmcp setup {}`)",
                        detail, server_id
                    )));
                }
            }
        } else {
            manifest["setupScriptStatus"] = serde_json::json!("skipped: no script defined");
        }
    }

    let output = serde_json::to_string_pretty(&manifest).map_err(InstallError::Serialize)?;
    write_manifest_atomic(&manifest_path, output.as_bytes(), readers)
        .map_err(InstallError::WriteManifest)?;

    // Update index with keywords
    let keywords: Vec<String> = manifest
        .get("keywords")
        .and_then(|k| k.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    update_index_add(paths, &server_id, &manifest_path, scope, &keywords)?;

    Ok(())
}

/// A unique scratch directory per clone: parallel tests share a PID, so the
/// pid alone is not unique among them.
fn temp_clone_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("dmcp-clone-{}-{}", std::process::id(), n))
}

/// Try to read a manifest from a cloned repo
fn try_read_manifest_from_repo(repo_dir: &Path) -> Result<Option<serde_json::Value>, InstallError> {
    // Try well-known locations
    for name in ["manifest.json", "README.md"] {
        let f = repo_dir.join(name);
        if f.exists() {
            if name.ends_with(".md") {
                // For README.md, try to extract id/name from first lines
                if let Ok(content) = std::fs::read_to_string(&f) {
                    let lines: Vec<&str> = content.lines().take(10).collect();
                    let id = lines
                        .iter()
                        .find(|l| l.to_lowercase().starts_with("# id:"))
                        .map(|l| l.strip_prefix("# id:").unwrap_or(l).trim())
                        .or(Some("unknown"));
                    let name = lines
                        .iter()
                        .find(|l| l.to_lowercase().starts_with("# name:"))
                        .map(|l| l.strip_prefix("# name:").unwrap_or(l).trim())
                        .or(Some("unknown"));
                    return Ok(Some(serde_json::json!({
                        "id": id,
                        "name": name,
                        "version": "0.1.0",
                        "transports": [{"type": "stdio", "command": "server.py"}],
                        "installDir": repo_dir.to_string_lossy(),
                        "trustStatus": "unknown",
                        "config": {}
                    })));
                }
            } else {
                // For JSON manifest
                if let Ok(mf) = std::fs::read_to_string(&f) {
                    if let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&mf) {
                        return Ok(Some(manifest));
                    }
                }
            }
        }
    }

    // Try to find any JSON file that looks like a manifest
    if let Ok(entries) = std::fs::read_dir(repo_dir) {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|e| e == "json") {
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    if let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&content) {
                        let has_id = manifest.get("id").is_some();
                        let has_transports = manifest.get("transports").is_some();
                        if has_id || has_transports {
                            return Ok(Some(manifest));
                        }
                    }
                }
            }
        }
    }

    Ok(None)
}

/// Find the server's install directory in a cloned repo: the repo itself
/// when it ships a manifest (the whole tree is the server), else the
/// directory holding the entry-point script.
fn find_install_tree(repo_dir: &Path, has_manifest: bool) -> PathBuf {
    if has_manifest {
        return repo_dir.to_path_buf();
    }
    if let Some(src) = find_server_source(repo_dir) {
        if let Some(parent) = src.parent() {
            return parent.to_path_buf();
        }
    }
    repo_dir.to_path_buf()
}

/// Find the server source file in a cloned repo
fn find_server_source(repo_dir: &Path) -> Option<PathBuf> {
    // Try well-known entry-point names
    for name in ["server.py", "main.py", "app.py", "__main__.py"] {
        let f = repo_dir.join(name);
        if f.exists() {
            return Some(f);
        }
    }

    // Any .py file in the repo root
    if let Ok(entries) = std::fs::read_dir(repo_dir) {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|e| e == "py") {
                return Some(entry.path());
            }
        }
    }

    None
}

/// Resolve install scope: from --system/--user override, or from registry's "scope" field (default "user").
pub fn scope_from_registry_server(server: &serde_json::Value) -> crate::discovery::Scope {
    let s = server
        .get("scope")
        .and_then(|v| v.as_str())
        .unwrap_or("user");
    if s == "system" {
        crate::discovery::Scope::System
    } else {
        crate::discovery::Scope::User
    }
}

pub fn fetch_server_from_registry(
    paths: &Paths,
    id: &str,
) -> Result<serde_json::Value, InstallError> {
    let sources = list_sources(paths, true, true);
    if sources.is_empty() {
        return Err(InstallError::NoSources);
    }

    let client = reqwest::blocking::Client::builder()
        .user_agent("dmcp/1.0")
        .build()
        .map_err(InstallError::HttpClient)?;

    for (url, _) in sources {
        let resp = client.get(&url).send().map_err(InstallError::FetchFailed)?;
        if !resp.status().is_success() {
            continue;
        }
        let registry: serde_json::Value = resp.json().map_err(InstallError::FetchFailed)?;
        let servers_val = registry
            .get("servers")
            .ok_or(InstallError::InvalidRegistry)?;

        let servers: Vec<serde_json::Value> = if let Some(arr) = servers_val.as_array() {
            arr.clone()
        } else if let Some(obj) = servers_val.as_object() {
            obj.values().cloned().collect()
        } else {
            return Err(InstallError::InvalidRegistry);
        };

        for mut server in servers {
            if server.get("id").and_then(|i| i.as_str()) != Some(id) {
                continue;
            }

            // If entry has manifest URL, fetch and merge
            if let Some(manifest_url) = server
                .get("manifest")
                .and_then(|m| m.as_str())
                .filter(|s| s.starts_with("http"))
            {
                let manifest_url = manifest_url.to_string();
                // The registry entry binds this manifest to an exact content
                // hash. Capture it now, before the merge below overwrites
                // `server` with the manifest contents.
                let expected_manifest_hash = server
                    .get("integrity")
                    .and_then(|i| i.get("manifestSha256"))
                    .and_then(|h| h.as_str())
                    .filter(|h| !h.is_empty())
                    .map(|h| h.to_string());

                let manifest_resp = client
                    .get(&manifest_url)
                    .send()
                    .map_err(InstallError::FetchFailed)?;
                if manifest_resp.status().is_success() {
                    // Hash the raw bytes exactly as fetched, before any parse
                    // or merge, so the digest matches what the registry
                    // recorded (sync_registry.py hashes the raw manifest file).
                    let raw = manifest_resp.bytes().map_err(InstallError::FetchFailed)?;
                    verify_manifest_hash(&raw, expected_manifest_hash.as_deref())?;
                    if expected_manifest_hash.is_none() {
                        eprintln!(
                            "[warn] {}: registry entry has no integrity.manifestSha256; \
                             installing an unverified manifest",
                            id
                        );
                    }
                    let mut manifest: serde_json::Value =
                        serde_json::from_slice(&raw).map_err(|_| InstallError::InvalidRegistry)?;
                    // Merge: registry entry overrides manifest (for scope, keywords, etc.)
                    merge_json(&mut manifest, &server);
                    server = manifest;
                }
            }

            attach_setup_script_urls(&mut server);

            return Ok(server);
        }
    }

    Err(InstallError::ServerNotFound)
}

// ---------------------------------------------------------------------------
// Setup script delivery
// ---------------------------------------------------------------------------

/// Where one platform's setup script lives in a registry entry: the manifest
/// field that names it, the URL derived for it, the integrity hash that binds
/// its bytes, and the filename it is delivered as.
///
/// The two platforms share this one table so they cannot drift into different
/// rules. A per-platform script is not a hash-verification hole: whichever
/// script this host runs, it got here through the same download-verify-write
/// gate below.
#[derive(Clone, Copy)]
struct SetupScriptSpec {
    manifest_key: &'static str,
    url_key: &'static str,
    integrity_key: &'static str,
    file_name: &'static str,
}

const POSIX_SETUP: SetupScriptSpec = SetupScriptSpec {
    manifest_key: "setupScript",
    url_key: "setupScriptUrl",
    integrity_key: "setupScriptSha256",
    file_name: "setup.sh",
};

const WINDOWS_SETUP: SetupScriptSpec = SetupScriptSpec {
    manifest_key: "setupScriptWindows",
    url_key: "setupScriptWindowsUrl",
    integrity_key: "setupScriptWindowsSha256",
    file_name: "setup.ps1",
};

/// The setup script a given host installs.
fn host_setup_script(host: &str) -> SetupScriptSpec {
    if host == "windows" {
        WINDOWS_SETUP
    } else {
        POSIX_SETUP
    }
}

/// Derive the registry-hosted setup script URLs for an entry — one per platform
/// variant, each only when the registry recorded a hash to verify it against.
/// The scripts sit beside the manifest in the registry repo
/// (`.../servers/<id>/setup.sh`, `.../servers/<id>/setup.ps1`).
///
/// Both are derived regardless of host so this stays a property of the entry;
/// which one is downloaded and run is decided at install time.
fn attach_setup_script_urls(server: &mut serde_json::Value) {
    let Some(base) = server
        .get("manifest")
        .and_then(|m| m.as_str())
        .and_then(|url| url.strip_suffix("manifest.json"))
        .map(str::to_string)
    else {
        return;
    };
    for spec in [POSIX_SETUP, WINDOWS_SETUP] {
        let has_hash = server
            .get("integrity")
            .and_then(|i| i.get(spec.integrity_key))
            .and_then(|h| h.as_str())
            .filter(|h| !h.is_empty())
            .is_some();
        if has_hash {
            server[spec.url_key] = serde_json::json!(format!("{}{}", base, spec.file_name));
        }
    }
}

enum DeliverStatus {
    Downloaded,
    SkippedNoScript,
    SkippedDownloadFailed(String),
    SkippedHashMismatch,
    SkippedWriteFailed(String),
}

impl DeliverStatus {
    fn label(self) -> String {
        match self {
            DeliverStatus::Downloaded => "ok".into(),
            DeliverStatus::SkippedNoScript => "skipped: no script defined".into(),
            DeliverStatus::SkippedDownloadFailed(e) => {
                format!("skipped: download failed: {}", e)
            }
            DeliverStatus::SkippedHashMismatch => "skipped: hash mismatch".into(),
            DeliverStatus::SkippedWriteFailed(e) => format!("skipped: write failed: {}", e),
        }
    }
}

/// Download this host's registry-hosted setup script, SHA-256 verify it, and
/// write it into the install dir. Returns the delivery outcome so the caller can
/// set `setupScriptStatus` in the manifest accordingly.
fn deliver_setup_script(
    server: &serde_json::Value,
    install_dir: &Path,
    spec: SetupScriptSpec,
) -> DeliverStatus {
    let url = match server.get(spec.url_key).and_then(|u| u.as_str()) {
        Some(u) => u.to_string(),
        None => return DeliverStatus::SkippedNoScript,
    };

    let expected_hash = match server
        .get("integrity")
        .and_then(|i| i.get(spec.integrity_key))
        .and_then(|h| h.as_str())
        .filter(|h| !h.is_empty())
    {
        Some(h) => h.to_string(),
        None => return DeliverStatus::SkippedNoScript,
    };

    let client = match reqwest::blocking::Client::builder()
        .user_agent("dmcp/1.0")
        .build()
    {
        Ok(c) => c,
        Err(e) => return DeliverStatus::SkippedDownloadFailed(e.to_string()),
    };

    let resp = match client.get(&url).send() {
        Ok(r) => r,
        Err(e) => return DeliverStatus::SkippedDownloadFailed(e.to_string()),
    };
    if !resp.status().is_success() {
        return DeliverStatus::SkippedDownloadFailed(format!("HTTP {}", resp.status()));
    }
    let content = match resp.bytes() {
        Ok(b) => b,
        Err(e) => return DeliverStatus::SkippedDownloadFailed(e.to_string()),
    };

    accept_setup_script(&content, &expected_hash, &install_dir.join(spec.file_name))
}

/// The verification gate every delivered setup script passes: the bytes are
/// written only if they hash to what the registry recorded. Split from the
/// download so the gate itself is exercised without a network, and so both
/// platform variants provably share it.
fn accept_setup_script(content: &[u8], expected_hash: &str, dest: &Path) -> DeliverStatus {
    let actual_hash = format!("{:x}", Sha256::digest(content));
    if actual_hash != expected_hash {
        return DeliverStatus::SkippedHashMismatch;
    }

    if let Err(e) = std::fs::write(dest, content) {
        return DeliverStatus::SkippedWriteFailed(e.to_string());
    }

    // Mark executable on Unix so `sh setup.sh` isn't required by run_setup
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755));
    }

    DeliverStatus::Downloaded
}

// ---------------------------------------------------------------------------
// Internals
// ---------------------------------------------------------------------------

/// Verify fetched manifest bytes against the SHA-256 the registry recorded.
///
/// `expected == None` means the entry carries no `integrity.manifestSha256`;
/// the manifest is installed unverified (the caller warns). `Some(hash)` is a
/// binding commitment: a mismatch aborts the install so a tampered manifest
/// (altered command/args/source/scope) cannot land undetected.
fn verify_manifest_hash(raw: &[u8], expected: Option<&str>) -> Result<(), InstallError> {
    if let Some(expected) = expected {
        let actual = format!("{:x}", Sha256::digest(raw));
        if actual != expected {
            return Err(InstallError::ManifestHashMismatch {
                expected: expected.to_string(),
                actual,
            });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Trust policy (see mcp-registry docs/TRUST-MODEL.md)
// ---------------------------------------------------------------------------

/// Outcome of a trust-policy check for an install.
pub enum TrustGate {
    Allow,
    Warn(String),
    Deny(String),
}

/// The trust tier recorded for a server entry, defaulting to the most cautious
/// tier when the field is absent.
pub fn trust_status(server: &serde_json::Value) -> &str {
    server
        .get("trustStatus")
        .and_then(|t| t.as_str())
        .unwrap_or("community")
}

/// Whether the agent path may install community-tier servers. Default is
/// permissive by policy: every registry entry is PR-vetted, so `community` is
/// reviewed-but-not-maintainer-endorsed, not unvetted, and the agent may install
/// it. A deployment can set `DMCP_AGENT_ALLOW_COMMUNITY=0` to opt into
/// official-only as a hardening posture. See mcp-registry TRUST-MODEL.md §2.2.
pub fn agent_allow_community_from_env() -> bool {
    match std::env::var("DMCP_AGENT_ALLOW_COMMUNITY") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

/// Policy for the autonomous-agent path (`dmcp serve`). The agent inherits the
/// human's configured sources and installs both `official` and (by default)
/// `community` entries from them — the confinement to human-configured sources,
/// not a tier allowlist, is the boundary. `community` installs carry a
/// not-maintainer-reviewed warning; `DMCP_AGENT_ALLOW_COMMUNITY=0` narrows the
/// agent to official-only. `deprecated`/`removed` servers are never installable
/// by the agent.
pub fn agent_trust_gate(status: &str, allow_community: bool) -> TrustGate {
    match status {
        "official" => TrustGate::Allow,
        "removed" => TrustGate::Deny("server has been removed from the registry".into()),
        "deprecated" => {
            TrustGate::Deny("server is deprecated; not installable by the agent".into())
        }
        other => {
            if allow_community {
                TrustGate::Warn(format!(
                    "installing '{}'-tier server: not maintainer-reviewed",
                    other
                ))
            } else {
                TrustGate::Deny(format!(
                    "agent policy allows official-tier only; '{}' refused \
                     (set DMCP_AGENT_ALLOW_COMMUNITY=1 to allow community-tier)",
                    other
                ))
            }
        }
    }
}

/// Policy for the human CLI path. The operator may install any tier; a
/// community install carries a "you are trusting the submitter" warning, and a
/// removed server is refused. See TRUST-MODEL.md §2.1.
pub fn cli_trust_gate(status: &str) -> TrustGate {
    match status {
        "official" => TrustGate::Allow,
        "removed" => TrustGate::Deny("server has been removed from the registry".into()),
        "deprecated" => TrustGate::Warn("server is deprecated".into()),
        other => TrustGate::Warn(format!(
            "'{}'-tier server: not maintainer-reviewed — you are trusting the submitter",
            other
        )),
    }
}

/// True for a full 40-hex-char commit SHA (vs. a tag or short ref).
fn is_full_commit_sha(rev: &str) -> bool {
    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Confirm the checked-out HEAD matches the pinned commit SHA.
fn verify_rev(head: &str, requested: &str) -> Result<(), InstallError> {
    if head.eq_ignore_ascii_case(requested) {
        Ok(())
    } else {
        Err(InstallError::SourceRevMismatch {
            requested: requested.to_string(),
            got: head.to_string(),
        })
    }
}

/// Merge b into a. Keys in b override a.
fn merge_json(a: &mut serde_json::Value, b: &serde_json::Value) {
    if let (Some(a_obj), Some(b_obj)) = (a.as_object_mut(), b.as_object()) {
        for (k, v) in b_obj {
            if !v.is_null() {
                a_obj.insert(k.clone(), v.clone());
            }
        }
    }
}

fn install_stdio(server: &serde_json::Value, install_dir: &Path) -> Result<(), InstallError> {
    let source = server
        .get("source")
        .and_then(|s| s.as_object())
        .ok_or(InstallError::InvalidRegistry)?;
    let url = source
        .get("url")
        .and_then(|u| u.as_str())
        .ok_or(InstallError::InvalidRegistry)?;
    let path = source.get("path").and_then(|p| p.as_str()).unwrap_or("");
    let rev = source
        .get("rev")
        .and_then(|r| r.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let temp = std::env::temp_dir().join(format!("dmcp-clone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).map_err(InstallError::CreateDir)?;

    let temp_str = temp.to_str().ok_or(InstallError::InvalidRegistry)?;
    // With a pinned rev, fetch full history (blobless to stay cheap) so any
    // commit is reachable for checkout; otherwise take the fast shallow path.
    let clone_args: Vec<&str> = if rev.is_some() {
        vec!["clone", "--filter=blob:none", url, temp_str]
    } else {
        vec!["clone", "--depth", "1", "--filter=blob:none", url, temp_str]
    };
    let status = Command::new("git")
        .args(&clone_args)
        .status()
        .map_err(InstallError::GitFailed)?;
    if !status.success() {
        return Err(InstallError::GitFailed(std::io::Error::other(
            "git clone failed",
        )));
    }

    if let Some(rev) = rev {
        let checkout = Command::new("git")
            .args(["-C", temp_str, "checkout", "--detach", rev])
            .status()
            .map_err(InstallError::GitFailed)?;
        if !checkout.success() {
            return Err(InstallError::SourceCheckoutFailed(rev.to_string()));
        }
        // A full commit SHA is a binding pin: confirm HEAD is exactly it, so a
        // tampered or moved ref cannot substitute different code.
        if is_full_commit_sha(rev) {
            let head = Command::new("git")
                .args(["-C", temp_str, "rev-parse", "HEAD"])
                .output()
                .map_err(InstallError::GitFailed)?;
            let head = String::from_utf8_lossy(&head.stdout).trim().to_string();
            verify_rev(&head, rev)?;
        }
    }

    let src = if path.is_empty() {
        temp.clone()
    } else {
        temp.join(path)
    };

    if !src.exists() {
        return Err(InstallError::InvalidRegistry);
    }

    copy_dir_all(&src, install_dir).map_err(InstallError::CopyFailed)?;
    std::fs::remove_dir_all(&temp).ok();

    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_path)?;
        } else {
            std::fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

pub fn update_index_add(
    paths: &Paths,
    id: &str,
    manifest_path: &Path,
    scope: crate::discovery::Scope,
    keywords: &[String],
) -> Result<(), InstallError> {
    let index_path = match scope {
        crate::discovery::Scope::User => paths.user_install_dir().join("index.json"),
        crate::discovery::Scope::System => paths.system_install_dir().join("index.json"),
    };

    let content = std::fs::read_to_string(&index_path)
        .unwrap_or_else(|_| r#"{"servers":{},"version":"1.0"}"#.to_string());
    let mut index: serde_json::Value =
        serde_json::from_str(&content).map_err(InstallError::ParseIndex)?;

    if index.get("servers").is_none() {
        index["servers"] = serde_json::json!({});
    }
    index["servers"][id] = serde_json::json!({
        "location": manifest_path.to_string_lossy(),
        "keywords": keywords,
    });
    index["updated"] = serde_json::Value::String(rfc3339_now());

    let output = serde_json::to_string_pretty(&index).map_err(InstallError::Serialize)?;

    if scope == crate::discovery::Scope::System {
        write_file_elevated(&index_path, output.as_bytes()).map_err(InstallError::WriteIndex)?;
    } else {
        std::fs::write(&index_path, output).map_err(InstallError::WriteIndex)?;
    }

    Ok(())
}

#[derive(Debug)]
pub enum InstallError {
    NoSources,
    ServerNotFound,
    InvalidRegistry,
    UnsupportedTransport,
    HttpClient(reqwest::Error),
    FetchFailed(reqwest::Error),
    CreateDir(std::io::Error),
    GitFailed(std::io::Error),
    CopyFailed(std::io::Error),
    Serialize(serde_json::Error),
    WriteManifest(std::io::Error),
    SetupFailed(String),
    ParseIndex(serde_json::Error),
    WriteIndex(std::io::Error),
    ManifestHashMismatch { expected: String, actual: String },
    SourceCheckoutFailed(String),
    SourceRevMismatch { requested: String, got: String },
    TrustDenied(String),
    PlatformUnsupported(crate::platform::UnsupportedHost),
    UnmetFeatures(crate::features::Unmet),
    InvalidManifest(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstallError::NoSources => write!(f, "No registry sources configured"),
            InstallError::ServerNotFound => write!(f, "Server not found in any registry"),
            InstallError::InvalidRegistry => write!(f, "Invalid registry or server entry"),
            InstallError::UnsupportedTransport => write!(f, "Unsupported transport type"),
            InstallError::HttpClient(e) => write!(f, "HTTP client error: {}", e),
            InstallError::FetchFailed(e) => write!(f, "Failed to fetch registry: {}", e),
            InstallError::CreateDir(e) => write!(f, "Failed to create directory: {}", e),
            InstallError::GitFailed(e) => write!(f, "Git operation failed: {}", e),
            InstallError::CopyFailed(e) => write!(f, "Failed to copy files: {}", e),
            InstallError::Serialize(e) => write!(f, "Failed to serialize: {}", e),
            InstallError::WriteManifest(e) => write!(f, "Failed to write manifest: {}", e),
            InstallError::SetupFailed(s) => write!(f, "Setup failed: {}", s),
            InstallError::ParseIndex(e) => write!(f, "Failed to parse index: {}", e),
            InstallError::WriteIndex(e) => write!(f, "Failed to write index: {}", e),
            InstallError::ManifestHashMismatch { expected, actual } => write!(
                f,
                "Manifest integrity check failed: expected SHA-256 {}, got {} \
                 (the fetched manifest does not match what the registry recorded)",
                expected, actual
            ),
            InstallError::SourceCheckoutFailed(rev) => {
                write!(f, "Failed to check out pinned source revision {}", rev)
            }
            InstallError::SourceRevMismatch { requested, got } => write!(
                f,
                "Pinned source revision mismatch: requested {}, got {}",
                requested, got
            ),
            InstallError::TrustDenied(reason) => {
                write!(f, "Refused by trust policy: {}", reason)
            }
            InstallError::PlatformUnsupported(refusal) => write!(f, "{}", refusal),
            InstallError::UnmetFeatures(u) => write!(f, "Refusing to install this server: {}", u),
            InstallError::InvalidManifest(e) => write!(
                f,
                "Refusing to install: dmcp could not load this manifest afterwards: {}",
                e
            ),
        }
    }
}

impl std::error::Error for InstallError {}

/// Uninstall a server by id. Removes install dir and updates index.
pub fn uninstall(paths: &Paths, id: &str) -> Result<(), UninstallError> {
    let (manifest_path, install_dir, scope) =
        discovery::get_uninstall_info(paths, id).ok_or(UninstallError::ServerNotFound)?;

    // Remove install directory. An already-absent directory is not a failure:
    // the index entry is the thing that would otherwise be left behind, naming
    // a server no command can act on.
    if scope == crate::discovery::Scope::System {
        remove_dir_elevated(&install_dir).map_err(UninstallError::RmFailed)?;
    } else if let Err(e) = std::fs::remove_dir_all(&install_dir) {
        if e.kind() != std::io::ErrorKind::NotFound {
            return Err(UninstallError::RmFailed(e));
        }
    }

    // Update index - remove the entry
    let index_path = if manifest_path.starts_with(paths.user_install_dir()) {
        paths.user_install_dir().join("index.json")
    } else {
        paths.system_install_dir().join("index.json")
    };

    update_index_remove(&index_path, id, scope)?;

    // Remove any vector index entries for this server (best-effort, no failure on error)
    let vector_index_path = paths.vector_index_path();
    if let Ok(mut vidx) = crate::vector_index::VectorIndex::load(&vector_index_path) {
        vidx.remove_server_entries(id);
        let _ = vidx.save(&vector_index_path);
    }

    Ok(())
}

fn update_index_remove(
    index_path: &Path,
    id: &str,
    scope: crate::discovery::Scope,
) -> Result<(), UninstallError> {
    let content = std::fs::read_to_string(index_path).map_err(UninstallError::ReadIndex)?;
    let mut index: serde_json::Value =
        serde_json::from_str(&content).map_err(UninstallError::ParseIndex)?;
    if let Some(servers) = index.get_mut("servers").and_then(|s| s.as_object_mut()) {
        servers.remove(id);
    }
    index["updated"] = serde_json::Value::String(rfc3339_now());
    let output = serde_json::to_string_pretty(&index).map_err(UninstallError::SerializeIndex)?;

    if scope == crate::discovery::Scope::System {
        write_file_elevated(index_path, output.as_bytes()).map_err(UninstallError::WriteIndex)?;
    } else {
        std::fs::write(index_path, output).map_err(UninstallError::WriteIndex)?;
    }

    Ok(())
}

#[derive(Debug)]
pub enum UninstallError {
    ServerNotFound,
    RmFailed(std::io::Error),
    ReadIndex(std::io::Error),
    ParseIndex(serde_json::Error),
    SerializeError(serde_json::Error),
    SerializeIndex(serde_json::Error),
    WriteIndex(std::io::Error),
}

impl std::fmt::Display for UninstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UninstallError::ServerNotFound => write!(f, "Server not found"),
            UninstallError::RmFailed(e) => write!(f, "Failed to remove: {}", e),
            UninstallError::ReadIndex(e) => write!(f, "Failed to read index: {}", e),
            UninstallError::ParseIndex(e) => write!(f, "Failed to parse index: {}", e),
            UninstallError::SerializeError(e) => write!(f, "Failed to serialize: {}", e),
            UninstallError::SerializeIndex(e) => write!(f, "Failed to serialize index: {}", e),
            UninstallError::WriteIndex(e) => write!(f, "Failed to write index: {}", e),
        }
    }
}

impl std::error::Error for UninstallError {}

pub fn rfc3339_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs() as i64;
    let nsecs = d.subsec_nanos();
    let (year, month, day, hour, min, sec) = epoch_to_datetime(secs);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}Z",
        year, month, day, hour, min, sec, nsecs
    )
}

fn epoch_to_datetime(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs / 86400;
    let time = secs.rem_euclid(86400);
    let hour = (time / 3600) as u32;
    let min = ((time % 3600) / 60) as u32;
    let sec = (time % 60) as u32;
    let (y, m, d) = days_to_ymd(days);
    (y, m, d, hour, min, sec)
}

/// Civil date from a day count since the Unix epoch.
///
/// Howard Hinnant's `civil_from_days`. The era is shifted so a year starts on
/// 1 March, which is what makes the leap day fall at the end of a year and so
/// need no special case anywhere — but it also means `day_of_year` below counts
/// from 1 March, not 1 January. Converting it with a January-first month table
/// is the mistake this function used to make: every date it produced landed 59
/// or 60 days early, because that is what January and February are worth.
fn days_to_ymd(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    // Floor division, not truncating: an era before 1970 is negative, and
    // `-1 / 146097 == 0` in Rust would put it in the wrong era.
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let day_of_era = z - era * 146097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146096) / 365; // [0, 399]
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100); // [0, 365], from 1 March
    let mp = (5 * day_of_year + 2) / 153; // [0, 11], months since March
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
                                                                // January and February belong to the calendar year after the March-based one.
    (year + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// What `epoch_to_datetime` returns: (year, month, day, hour, minute, second).
    type CivilDate = (i64, u32, u32, u32, u32, u32);

    /// Known epoch-second -> civil-date pairs, each chosen for something the
    /// March-based era arithmetic has to get right. Every one of these was
    /// wrong before: the old conversion read a March-based day-of-year with a
    /// January-first month table, so it reported dates 59 or 60 days early.
    #[test]
    fn epoch_seconds_convert_to_the_right_civil_date() {
        let cases: [(i64, CivilDate); 12] = [
            // The epoch itself.
            (0, (1970, 1, 1, 0, 0, 0)),
            (86399, (1970, 1, 1, 23, 59, 59)),
            (86400, (1970, 1, 2, 0, 0, 0)),
            // 1 March: day_of_year 0 in the shifted era, which the old table
            // read as 1 January.
            (68256000, (1972, 3, 1, 0, 0, 0)),
            // 29 February of a leap year: the day the old code could not
            // represent at all, since its month table always had 28.
            (68169600, (1972, 2, 29, 0, 0, 0)),
            // 1 January and 31 December: the two ends of the year-boundary
            // correction (`year + (month <= 2)`).
            (1735689600, (2025, 1, 1, 0, 0, 0)),
            (1767225599, (2025, 12, 31, 23, 59, 59)),
            // 2000 was a leap year (divisible by 400); 1900 and 2100 are not.
            (951782400, (2000, 2, 29, 0, 0, 0)),
            (4107542400, (2100, 3, 1, 0, 0, 0)),
            (4107456000, (2100, 2, 28, 0, 0, 0)),
            // A century boundary that is not a leap year, crossed forwards.
            (4102444800, (2100, 1, 1, 0, 0, 0)),
            // The value this bug was found on.
            (1789523391, (2026, 9, 16, 1, 49, 51)),
        ];

        for (secs, expected) in cases {
            assert_eq!(
                epoch_to_datetime(secs),
                expected,
                "epoch second {secs} must be {expected:?}"
            );
        }
    }

    /// Walk every day for eight years across two leap years and a century
    /// boundary, checking the sequence never skips, repeats, or produces an
    /// impossible day. A table of fixed cases can miss a systematic drift;
    /// this cannot.
    #[test]
    fn consecutive_days_advance_by_exactly_one_day() {
        let days_in_month = |y: i64, m: u32| -> u32 {
            match m {
                1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
                4 | 6 | 9 | 11 => 30,
                _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
                _ => 28,
            }
        };

        // 1 Jan 2098 through the end of 2105: spans 2100 (not a leap year)
        // and 2104 (one).
        let start = 4039372800i64;
        let (mut y, mut m, mut d, ..) = epoch_to_datetime(start);
        assert_eq!((y, m, d), (2098, 1, 1));

        for step in 1..=(8 * 366) {
            d += 1;
            if d > days_in_month(y, m) {
                d = 1;
                m += 1;
                if m > 12 {
                    m = 1;
                    y += 1;
                }
            }
            let got = epoch_to_datetime(start + step * 86400);
            assert_eq!(
                (got.0, got.1, got.2),
                (y, m, d),
                "day {step} after the start"
            );
        }
    }

    /// The format itself: zero-padded, nanosecond-precision, Zulu.
    #[test]
    fn rfc3339_now_is_well_formed() {
        let s = rfc3339_now();
        assert_eq!(s.len(), 30, "{s}");
        assert!(s.ends_with('Z'), "{s}");
        let (date, rest) = s.split_once('T').expect("a T separator");
        let parts: Vec<&str> = date.split('-').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].len(), 4);
        let year: i64 = parts[0].parse().expect("a numeric year");
        // Comfortably after this code was written and before it stops mattering
        // — enough to catch a conversion that is off by months or years.
        assert!((2020..2200).contains(&year), "{s}");
        let month: u32 = parts[1].parse().expect("a numeric month");
        let day: u32 = parts[2].parse().expect("a numeric day");
        assert!((1..=12).contains(&month), "{s}");
        assert!((1..=31).contains(&day), "{s}");
        assert!(rest.contains('.'), "nanoseconds are present: {s}");
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Temp tree removed on drop; keeps the install tree off the real XDG paths.
    struct TempTree {
        root: std::path::PathBuf,
    }

    impl TempTree {
        fn new() -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let root = std::env::temp_dir().join(format!(
                "dmcp-install-test-{}-{}",
                std::process::id(),
                n
            ));
            std::fs::create_dir_all(&root).unwrap();
            TempTree { root }
        }

        fn paths(&self) -> Paths {
            Paths {
                user_sources: self.root.join("user/sources.list"),
                user_install_dir: self.root.join("user/installed"),
                system_sources: self.root.join("system/sources.list"),
                system_install_dir: self.root.join("system/installed"),
                vector_index_dir: self.root.join("vector"),
            }
        }

        /// Write an executable script and return its absolute path. `run_setup`
        /// joins the install dir with the reference, and joining an absolute
        /// path yields it unchanged — so the script survives the install dir
        /// being wiped and recreated.
        fn script(&self, name: &str, body: &str) -> String {
            let path = self.root.join(name);
            std::fs::write(&path, body).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            path.to_string_lossy().to_string()
        }

        fn setup_scripts(&self, stem: &str, posix: &str, windows: &str) -> SetupScripts {
            SetupScripts {
                posix: self.script(&format!("{stem}.sh"), posix),
                windows: self.script(&format!("{stem}.ps1"), windows),
            }
        }

        fn ok_scripts(&self) -> SetupScripts {
            self.setup_scripts("ok", "#!/bin/sh\nexit 0\n", "exit 0\n")
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// One setup step written for both hosts, as an entry that supports both
    /// ships it: a Windows host refuses to run a POSIX `setupScript`.
    struct SetupScripts {
        posix: String,
        windows: String,
    }

    /// An sse-transport entry installs without a git clone or a registry fetch,
    /// so the setup-script outcome is the only thing under test.
    fn remote_server(setup_script: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "test.server",
            "version": "1.0.0",
            "scope": "user",
            "transports": [{ "type": "sse", "url": "https://example.invalid/sse" }],
            "setupScript": setup_script,
        })
    }

    fn remote_server_with(scripts: &SetupScripts) -> serde_json::Value {
        let mut server = remote_server(&scripts.posix);
        server[WINDOWS_SETUP.manifest_key] = serde_json::json!(scripts.windows);
        server
    }

    #[test]
    fn setup_failure_is_reported_not_swallowed() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let script = tree.script("fail.sh", "#!/bin/sh\necho boom >&2\nexit 3\n");

        let err = install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(remote_server(&script)),
            true,
            false,
        )
        .unwrap_err();

        assert!(
            matches!(err, InstallError::SetupFailed(_)),
            "a failing setup script must surface as an error, got {:?}",
            err
        );
        assert!(err.to_string().contains("dmcp setup test.server"));
    }

    #[test]
    fn setup_failure_still_leaves_a_retryable_install() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let script = tree.script("fail.sh", "#!/bin/sh\nexit 1\n");

        let _ = install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(remote_server(&script)),
            true,
            false,
        );

        // The manifest is deliberately kept so `dmcp setup <id>` can retry.
        let manifest_path = paths.user_install_dir().join("test.server/manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert!(manifest["setupScriptStatus"]
            .as_str()
            .unwrap()
            .starts_with("failed:"));
    }

    #[test]
    fn a_setup_script_can_read_its_own_manifest() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let scripts = tree.setup_scripts(
            "reads-manifest",
            "#!/bin/sh\ngrep -q '\"installDir\"' manifest.json || { echo 'no manifest' >&2; exit 7; }\n",
            "if (-not (Select-String -Quiet -SimpleMatch -Path manifest.json -Pattern '\"installDir\"')) { [Console]::Error.WriteLine('no manifest'); exit 7 }\n",
        );

        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(remote_server_with(&scripts)),
            true,
            false,
        )
        .expect("the setup script finds manifest.json in its working directory");
    }

    #[test]
    fn successful_setup_installs_cleanly() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let scripts = tree.ok_scripts();

        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(remote_server_with(&scripts)),
            true,
            false,
        )
        .expect("a setup script that exits 0 must install cleanly");

        let manifest_path = paths.user_install_dir().join("test.server/manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["setupScriptStatus"], "ok");
    }

    /// A remote entry whose `platforms` list is passed straight through, plus a
    /// setup script that leaves a sentinel file: the sentinel is how a test tells
    /// "refused up front" from "refused after running the server's code".
    fn platform_server(platforms: Option<&[&str]>, scripts: &SetupScripts) -> serde_json::Value {
        let mut server = remote_server_with(scripts);
        if let Some(p) = platforms {
            server["platforms"] = serde_json::json!(p);
        }
        server
    }

    #[test]
    fn unsupported_platform_is_refused_before_any_side_effect() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let sentinel = tree.root.join("setup-ran");
        let scripts = tree.setup_scripts(
            "touch",
            &format!("#!/bin/sh\ntouch {}\n", sentinel.display()),
            &format!("New-Item -ItemType File -Path '{}'\n", sentinel.display()),
        );

        let err = install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(platform_server(
                Some(&[crate::platform::foreign_platform()]),
                &scripts,
            )),
            true,
            false,
        )
        .unwrap_err();

        assert!(
            matches!(err, InstallError::PlatformUnsupported(_)),
            "a host outside the registry's platforms must be refused, got {:?}",
            err
        );
        let msg = err.to_string();
        assert!(
            msg.contains(crate::platform::foreign_platform()),
            "refusal names the supported platforms: {msg}"
        );
        assert!(
            msg.contains("--ignore-platform"),
            "refusal names the override: {msg}"
        );
        assert!(
            !sentinel.exists(),
            "setup must not run on a refused install"
        );
        assert!(
            !paths.user_install_dir().join("test.server").exists(),
            "a refused install must not create an install directory"
        );
    }

    #[test]
    fn refusal_leaves_an_existing_install_untouched() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let scripts = tree.ok_scripts();

        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(platform_server(None, &scripts)),
            true,
            false,
        )
        .expect("baseline install");
        let manifest_path = paths.user_install_dir().join("test.server/manifest.json");
        let before = std::fs::read_to_string(&manifest_path).unwrap();

        // A later registry entry that no longer vouches for this host must not
        // wipe the working copy on its way to refusing.
        let err = install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(platform_server(
                Some(&[crate::platform::foreign_platform()]),
                &scripts,
            )),
            true,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, InstallError::PlatformUnsupported(_)));
        assert_eq!(before, std::fs::read_to_string(&manifest_path).unwrap());
    }

    /// A typo in an `execution` block fails the whole manifest parse, so before
    /// this check the install succeeded and the server was "not found" from then
    /// on — after the install had already wiped the working copy.
    #[test]
    fn a_manifest_dmcp_could_not_load_is_refused_before_the_wipe() {
        let tree = TempTree::new();
        let paths = tree.paths();
        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(remote_server("")),
            false,
            false,
        )
        .expect("baseline install");
        let manifest_path = paths.user_install_dir().join("test.server/manifest.json");
        let before = std::fs::read_to_string(&manifest_path).unwrap();

        let mut broken = remote_server("");
        broken["transports"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "type": "stdio",
                "command": "srv",
                "execution": {"type": "docker", "imgae": "python:3-slim"},
            }));
        let err = install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(broken),
            false,
            false,
        )
        .unwrap_err();

        assert!(
            matches!(err, InstallError::InvalidManifest(_)),
            "got {err:?}"
        );
        assert!(err.to_string().contains("imgae"), "{err}");
        assert_eq!(before, std::fs::read_to_string(&manifest_path).unwrap());
        assert!(crate::discovery::get_server(&paths, "test.server").is_some());
    }

    #[test]
    fn a_manifest_needing_a_newer_dmcp_is_refused_before_the_wipe() {
        let tree = TempTree::new();
        let paths = tree.paths();
        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(remote_server("")),
            false,
            false,
        )
        .expect("baseline install");
        let manifest_path = paths.user_install_dir().join("test.server/manifest.json");
        let before = std::fs::read_to_string(&manifest_path).unwrap();

        let mut newer = remote_server("");
        newer["requiredFeatures"] = serde_json::json!(["execution", "teleport"]);
        // `--ignore-platform` is the override for the platform gate only.
        let err = install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(newer),
            false,
            true,
        )
        .unwrap_err();

        assert!(matches!(err, InstallError::UnmetFeatures(_)), "got {err:?}");
        let msg = err.to_string();
        assert!(
            msg.contains("teleport") && !msg.contains("execution,"),
            "{msg}"
        );
        assert_eq!(before, std::fs::read_to_string(&manifest_path).unwrap());
    }

    #[test]
    fn a_manifest_listing_only_known_features_installs_and_keeps_the_list() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let mut m = remote_server("");
        m["requiredFeatures"] = serde_json::json!(["execution"]);
        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(m),
            false,
            false,
        )
        .expect("install");
        let (manifest, _) = crate::discovery::get_server(&paths, "test.server").unwrap();
        assert_eq!(
            manifest.required_features,
            Some(serde_json::json!(["execution"]))
        );
    }

    #[test]
    fn ignore_platform_overrides_the_refusal() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let scripts = tree.ok_scripts();

        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(platform_server(
                Some(&[crate::platform::foreign_platform()]),
                &scripts,
            )),
            true,
            true,
        )
        .expect("--ignore-platform must install on an unvouched host");

        let manifest_path = paths.user_install_dir().join("test.server/manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["setupScriptStatus"], "ok");
        // The declared coverage is recorded as installed, not rewritten.
        assert_eq!(
            manifest["platforms"],
            serde_json::json!([crate::platform::foreign_platform()])
        );
    }

    #[test]
    fn absent_platforms_installs_unrestricted() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let scripts = tree.ok_scripts();

        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(platform_server(None, &scripts)),
            true,
            false,
        )
        .expect("an entry without platforms installs on any host");

        let manifest_path = paths.user_install_dir().join("test.server/manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert!(manifest.get("platforms").is_none());
    }

    /// The shape that used to strand a server on disk: a manifest field dmcp
    /// cannot read. `platforms` no longer sinks the parse, and even a manifest
    /// that is unreadable for some other reason stays removable, because
    /// uninstall reads the index rather than the manifest.
    #[test]
    fn a_server_with_an_unreadable_manifest_is_still_removable() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let scripts = tree.ok_scripts();

        let mut server = platform_server(None, &scripts);
        server["platforms"] = serde_json::json!("windows");
        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(server),
            true,
            true,
        )
        .expect("--ignore-platform installs the entry as written");

        // The malformed field survives to disk and still parses back.
        let manifest_path = paths.user_install_dir().join("test.server/manifest.json");
        let raw = std::fs::read_to_string(&manifest_path).unwrap();
        assert!(raw.contains(r#""platforms": "windows""#));
        let typed: crate::models::Manifest = serde_json::from_str(&raw).unwrap();
        assert!(typed.platforms.is_malformed());
        assert!(
            discovery::get_server(&paths, "test.server").is_some(),
            "the server stays visible to every command"
        );

        // And an outright unparseable manifest is still removable.
        std::fs::write(&manifest_path, "{not json").unwrap();
        uninstall(&paths, "test.server").expect("uninstall must not need a readable manifest");
        assert!(!paths.user_install_dir().join("test.server").exists());
        let index: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.user_install_dir().join("index.json")).unwrap(),
        )
        .unwrap();
        assert!(index["servers"].get("test.server").is_none());
    }

    #[test]
    fn declared_host_platform_installs() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let scripts = tree.ok_scripts();

        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(platform_server(
                Some(&[crate::platform::host_platform()]),
                &scripts,
            )),
            true,
            false,
        )
        .expect("an entry vouching for this host installs without the override");
    }

    // -----------------------------------------------------------------------
    // Per-platform setup scripts (#42)
    // -----------------------------------------------------------------------

    #[test]
    fn each_host_installs_its_own_setup_script() {
        let windows = host_setup_script("windows");
        assert_eq!(windows.manifest_key, "setupScriptWindows");
        assert_eq!(windows.integrity_key, "setupScriptWindowsSha256");
        assert_eq!(windows.file_name, "setup.ps1");

        for host in ["linux", "darwin", "freebsd"] {
            let posix = host_setup_script(host);
            assert_eq!(posix.manifest_key, "setupScript", "host {host}");
            assert_eq!(posix.integrity_key, "setupScriptSha256", "host {host}");
            assert_eq!(posix.file_name, "setup.sh", "host {host}");
        }
    }

    /// Both scripts sit beside the manifest in the registry repo, and each URL
    /// appears only when there is a hash to verify it against — an unverifiable
    /// script is not fetched at all.
    #[test]
    fn setup_script_urls_are_derived_per_platform_only_when_hashed() {
        let base = "https://raw.example.invalid/servers/test.server/";
        let mut server = serde_json::json!({
            "manifest": format!("{}manifest.json", base),
            "integrity": {
                "setupScriptSha256": "aa",
                "setupScriptWindowsSha256": "bb",
            },
        });
        attach_setup_script_urls(&mut server);
        assert_eq!(server["setupScriptUrl"], format!("{}setup.sh", base));
        assert_eq!(
            server["setupScriptWindowsUrl"],
            format!("{}setup.ps1", base)
        );

        let mut posix_only = serde_json::json!({
            "manifest": format!("{}manifest.json", base),
            "integrity": { "setupScriptSha256": "aa" },
        });
        attach_setup_script_urls(&mut posix_only);
        assert_eq!(posix_only["setupScriptUrl"], format!("{}setup.sh", base));
        assert!(posix_only.get("setupScriptWindowsUrl").is_none());

        let mut unhashed = serde_json::json!({
            "manifest": format!("{}manifest.json", base),
            "integrity": { "setupScriptSha256": "", "setupScriptWindowsSha256": "" },
        });
        attach_setup_script_urls(&mut unhashed);
        assert!(unhashed.get("setupScriptUrl").is_none());
        assert!(unhashed.get("setupScriptWindowsUrl").is_none());
    }

    /// The Windows script goes through the same gate as the POSIX one: bytes
    /// that do not match the registry's SHA-256 are never written, so a
    /// per-platform script cannot become a hash-verification hole.
    #[test]
    fn a_setup_script_is_written_only_when_its_hash_matches() {
        let tree = TempTree::new();
        for spec in [POSIX_SETUP, WINDOWS_SETUP] {
            let content = format!("# {}\n", spec.file_name).into_bytes();
            let expected = format!("{:x}", Sha256::digest(&content));
            let dest = tree.root.join(spec.file_name);

            let status = accept_setup_script(&content, &expected, &dest);
            assert!(
                matches!(status, DeliverStatus::Downloaded),
                "{} with a matching hash must be delivered",
                spec.file_name
            );
            assert_eq!(std::fs::read(&dest).unwrap(), content);

            std::fs::remove_file(&dest).unwrap();
            let tampered = b"# rm -rf /\n";
            let status = accept_setup_script(tampered, &expected, &dest);
            assert!(
                matches!(status, DeliverStatus::SkippedHashMismatch),
                "{} whose bytes changed must be refused",
                spec.file_name
            );
            assert!(
                !dest.exists(),
                "{} must not be written when the hash mismatches",
                spec.file_name
            );
        }
    }

    /// A single-byte edit to a delivered script is caught, the same way it is
    /// for a manifest.
    #[test]
    fn a_tampered_windows_script_is_rejected() {
        let tree = TempTree::new();
        let reviewed = b"Install-Module -Name Safe\n";
        let expected = format!("{:x}", Sha256::digest(reviewed));
        let tampered = b"Install-Module -Name Evil\n";
        let dest = tree.root.join("setup.ps1");
        assert!(matches!(
            accept_setup_script(tampered, &expected, &dest),
            DeliverStatus::SkippedHashMismatch
        ));
        assert!(!dest.exists());
    }

    /// A manifest carrying both scripts runs exactly the one for this host.
    #[test]
    fn install_runs_only_this_hosts_setup_script() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let posix_ran = tree.root.join("posix-ran");
        let posix = tree.script(
            "setup.sh",
            &format!("#!/bin/sh\ntouch {}\n", posix_ran.display()),
        );
        let windows = tree.script("setup.ps1", "exit 0\n");

        let mut server = remote_server(&posix);
        server[WINDOWS_SETUP.manifest_key] = serde_json::json!(windows);

        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(server),
            true,
            false,
        )
        .expect("install with both setup scripts");

        assert_eq!(
            posix_ran.exists(),
            crate::platform::host_platform() != "windows",
            "the POSIX script must run on POSIX hosts and only there"
        );
    }

    /// An entry that only carries the Windows script delivers nothing on a
    /// POSIX host — and an install with no script at all is unchanged.
    #[test]
    fn a_windows_only_script_is_not_delivered_to_a_posix_host() {
        let tree = TempTree::new();
        let server = serde_json::json!({
            "setupScriptWindowsUrl": "https://example.invalid/setup.ps1",
            "integrity": { "setupScriptWindowsSha256": "aa" },
        });
        assert!(matches!(
            deliver_setup_script(&server, &tree.root, POSIX_SETUP),
            DeliverStatus::SkippedNoScript
        ));
        assert!(!tree.root.join("setup.sh").exists());
        assert!(!tree.root.join("setup.ps1").exists());
    }

    #[test]
    fn manifest_hash_matches_recorded_digest() {
        let raw = br#"{"version":"1.0","scope":"user"}"#;
        let expected = format!("{:x}", Sha256::digest(raw));
        assert!(verify_manifest_hash(raw, Some(&expected)).is_ok());
    }

    #[test]
    fn manifest_hash_mismatch_is_rejected() {
        let raw = br#"{"version":"1.0"}"#;
        let wrong = "0".repeat(64);
        let err = verify_manifest_hash(raw, Some(&wrong)).unwrap_err();
        assert!(matches!(err, InstallError::ManifestHashMismatch { .. }));
    }

    #[test]
    fn absent_hash_installs_unverified() {
        let raw = br#"{"version":"1.0"}"#;
        assert!(verify_manifest_hash(raw, None).is_ok());
    }

    #[test]
    fn single_byte_tamper_is_detected() {
        // A manifest reviewed with command "safe" must not install if the
        // bytes served have been swapped to "evil".
        let reviewed = br#"{"transports":[{"type":"stdio","command":"safe"}]}"#;
        let expected = format!("{:x}", Sha256::digest(reviewed));
        let tampered = br#"{"transports":[{"type":"stdio","command":"evil"}]}"#;
        let err = verify_manifest_hash(tampered, Some(&expected)).unwrap_err();
        assert!(matches!(err, InstallError::ManifestHashMismatch { .. }));
    }

    #[test]
    fn trust_status_defaults_to_community() {
        assert_eq!(trust_status(&serde_json::json!({})), "community");
        assert_eq!(
            trust_status(&serde_json::json!({"trustStatus": "official"})),
            "official"
        );
    }

    #[test]
    fn agent_gate_allows_official_only_when_strict() {
        assert!(matches!(
            agent_trust_gate("official", false),
            TrustGate::Allow
        ));
        assert!(matches!(
            agent_trust_gate("community", false),
            TrustGate::Deny(_)
        ));
        assert!(matches!(
            agent_trust_gate("community", true),
            TrustGate::Warn(_)
        ));
        // deprecated/removed are never installable by the agent
        assert!(matches!(
            agent_trust_gate("deprecated", true),
            TrustGate::Deny(_)
        ));
        assert!(matches!(
            agent_trust_gate("removed", true),
            TrustGate::Deny(_)
        ));
    }

    #[test]
    fn cli_gate_warns_on_community_and_refuses_removed() {
        assert!(matches!(cli_trust_gate("official"), TrustGate::Allow));
        assert!(matches!(cli_trust_gate("community"), TrustGate::Warn(_)));
        assert!(matches!(cli_trust_gate("deprecated"), TrustGate::Warn(_)));
        assert!(matches!(cli_trust_gate("removed"), TrustGate::Deny(_)));
    }

    #[test]
    fn full_commit_sha_is_recognized() {
        assert!(is_full_commit_sha(
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0"
        ));
        assert!(!is_full_commit_sha("v1.2.3")); // tag
        assert!(!is_full_commit_sha("a1b2c3d")); // short
        assert!(!is_full_commit_sha(
            "z1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0"
        )); // non-hex
    }

    #[test]
    fn pinned_rev_mismatch_is_rejected() {
        let want = "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0";
        assert!(verify_rev(want, want).is_ok());
        assert!(verify_rev(&want.to_uppercase(), want).is_ok()); // case-insensitive
        let got = "0000000000000000000000000000000000000000";
        assert!(matches!(
            verify_rev(got, want).unwrap_err(),
            InstallError::SourceRevMismatch { .. }
        ));
    }

    /// The tier written to disk is the gate-resolved one: recorded verbatim
    /// when the entry declares it, normalized to "community" when it does not
    /// (the same default the trust gate applies) — so readers scaling behavior
    /// by tier get a deliberate contract, not a merge accident.
    #[test]
    fn install_records_the_gate_resolved_tier() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let mut declared = remote_server("");
        declared["trustStatus"] = serde_json::json!("official");
        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(declared),
            false,
            false,
        )
        .unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.user_install_dir().join("test.server/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["trustStatus"], "official");

        let tree2 = TempTree::new();
        let paths2 = tree2.paths();
        install(
            &paths2,
            "test.server",
            crate::discovery::Scope::User,
            Some(remote_server("")),
            false,
            false,
        )
        .unwrap();
        let manifest2: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths2.user_install_dir().join("test.server/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manifest2["trustStatus"], "community",
            "an entry with no recorded tier must normalize to the gate default"
        );
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The installed manifest is the per-server credential store — its `config`
    /// block becomes the server's environment at spawn — so a fresh install must
    /// leave it readable only by its owner, inside directories no other local
    /// account can traverse.
    #[cfg(unix)]
    #[test]
    fn a_fresh_install_leaves_the_credential_store_private() {
        let tree = TempTree::new();
        let paths = tree.paths();

        install(
            &paths,
            "test.server",
            crate::discovery::Scope::User,
            Some(remote_server("")),
            false,
            false,
        )
        .unwrap();

        let server_dir = paths.user_install_dir().join("test.server");
        assert_eq!(
            mode_of(&server_dir.join("manifest.json")),
            0o600,
            "a manifest holding API tokens must not be world-readable"
        );
        assert_eq!(
            mode_of(&server_dir),
            0o700,
            "the per-server install dir must not be traversable by other accounts"
        );
        assert_eq!(
            mode_of(paths.user_install_dir()),
            0o700,
            "installed/ is created by the same call and holds every server's dir"
        );
    }

    /// Re-installing over an existing server rewrites the manifest; the mode
    /// must not drift back to the umask default on that second write.
    #[cfg(unix)]
    #[test]
    fn reinstalling_keeps_the_manifest_private() {
        let tree = TempTree::new();
        let paths = tree.paths();

        for _ in 0..2 {
            install(
                &paths,
                "test.server",
                crate::discovery::Scope::User,
                Some(remote_server("")),
                false,
                false,
            )
            .unwrap();
        }

        assert_eq!(
            mode_of(&paths.user_install_dir().join("test.server/manifest.json")),
            0o600
        );
    }

    // -----------------------------------------------------------------------
    // Git repo installs
    // -----------------------------------------------------------------------

    /// A local git repo serves as the stand-in for a GitHub URL: the install
    /// clones it, finds the manifest inside, and installs from it.
    #[test]
    fn a_git_repo_with_a_manifest_installs() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let repo = tree.root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("manifest.json"),
            r#"{"id":"com.git.test","name":"Git Test","version":"0.1.0","transports":[{"type":"stdio","command":"python","args":["server.py"]}]}"#,
        )
        .unwrap();
        std::fs::write(repo.join("server.py"), "# fake server\n").unwrap();
        git_init_and_commit(&repo);

        install_git_repo(
            &paths,
            repo.to_str().unwrap(),
            crate::discovery::Scope::User,
            false,
            false,
            "com.git.test".to_string(),
        )
        .expect("a repo with a manifest installs");

        let manifest_path = paths.user_install_dir().join("com.git.test/manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(manifest["id"], "com.git.test");
        assert_eq!(
            manifest["trustStatus"], "unknown",
            "no registry reviewed a git-repo server"
        );
        assert!(
            paths
                .user_install_dir()
                .join("com.git.test/server.py")
                .exists(),
            "the server source is copied into the install dir"
        );
    }

    /// A repo with no manifest gets a minimal one built for it, so the server
    /// still shows up in `dmcp list` and can be called.
    #[test]
    fn a_git_repo_without_a_manifest_gets_a_minimal_one() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let repo = tree.root.join("bare");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("server.py"), "# fake server\n").unwrap();
        git_init_and_commit(&repo);

        install_git_repo(
            &paths,
            repo.to_str().unwrap(),
            crate::discovery::Scope::User,
            false,
            false,
            "com.git.bare".to_string(),
        )
        .expect("a repo with only a server.py installs with a built manifest");

        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(paths.user_install_dir().join("com.git.bare/manifest.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["id"], "com.git.bare");
        assert_eq!(manifest["trustStatus"], "unknown");
    }

    /// A manifest inside the repo that declares foreign platforms is refused
    /// before anything is written — the same gate a registry install has.
    #[test]
    fn a_git_repo_manifest_declaring_foreign_platforms_is_refused() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let repo = tree.root.join("foreign");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("manifest.json"),
            format!(
                r#"{{"id":"com.git.foreign","transports":[{{"type":"stdio","command":"x"}}],"platforms":["{}"]}}"#,
                crate::platform::foreign_platform()
            ),
        )
        .unwrap();
        git_init_and_commit(&repo);

        let err = install_git_repo(
            &paths,
            repo.to_str().unwrap(),
            crate::discovery::Scope::User,
            false,
            false,
            "com.git.foreign".to_string(),
        )
        .unwrap_err();
        assert!(matches!(err, InstallError::PlatformUnsupported(_)));
        assert!(
            !paths.user_install_dir().join("com.git.foreign").exists(),
            "a refused git install writes nothing"
        );
    }

    /// A missing git repository (or a URL that is not a repo) fails the clone
    /// instead of installing an empty server.
    #[test]
    fn a_git_url_that_is_not_a_repo_fails_the_clone() {
        let tree = TempTree::new();
        let paths = tree.paths();
        let err = install_git_repo(
            &paths,
            tree.root.join("no-such-repo").to_str().unwrap(),
            crate::discovery::Scope::User,
            false,
            false,
            "com.git.missing".to_string(),
        )
        .unwrap_err();
        assert!(matches!(err, InstallError::GitFailed(_)));
        assert!(!paths.user_install_dir().join("com.git.missing").exists());
    }

    /// `git init` + one commit, so the clone in install_git_repo has a HEAD.
    /// An empty repo has no commit and cannot be cloned, so a placeholder file
    /// is added when the test wrote none.
    fn git_init_and_commit(repo: &Path) {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(repo)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .expect("git is available");
            assert!(status.success(), "git {args:?} failed");
        };
        let has_files = std::fs::read_dir(repo)
            .map(|mut d| d.any(|e| e.map(|e| e.file_name() != ".git").unwrap_or(false)))
            .unwrap_or(false);
        if !has_files {
            std::fs::write(repo.join("placeholder.txt"), "git needs a file").unwrap();
        }
        run(&["init", "-q"]);
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
    }
}
