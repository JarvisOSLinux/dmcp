//! Sync the local vector index from registry sources.
//!
//! Downloads all server/tool embeddings from configured registry sources
//! and stores them in the local vector index for semantic search.

use std::time::Duration;

use crate::doc_comments;
use crate::install::rfc3339_now;
use crate::paths::Paths;
use crate::sources::list_sources;
use crate::vector_index::{EmbeddingSpec, VectorEntry, VectorIndex, VectorIndexError};

/// Result of a sync-index operation.
pub struct SyncResult {
    pub servers_indexed: usize,
    pub tools_indexed: usize,
    pub errors: Vec<String>,
    /// Entries kept from the last sync because a source could not be reached.
    pub kept: usize,
}

#[derive(Debug)]
pub enum SyncError {
    VectorIndex(VectorIndexError),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SyncError::VectorIndex(e) => write!(f, "Vector index error: {}", e),
        }
    }
}

impl std::error::Error for SyncError {}

/// Download all server/tool embeddings from registry sources and update the local index.
///
/// - Replaces all `"registry"` entries with fresh data.
/// - Keeps `"local"` entries (from `dmcp index-server`) unchanged.
/// - If a local entry is missing a description, falls back to `@mcp.tool`
///   docstrings found in the server's install directory.
/// - If a registry is unreachable, reports a warning, keeps what the index
///   had from the last sync (see [`apply_fetches`]) and continues.
/// - Updates `embedding_spec` from the first server that declares one.
pub fn sync_index(paths: &Paths) -> Result<SyncResult, SyncError> {
    let index_path = paths.vector_index_path();

    let mut index = VectorIndex::load(&index_path).map_err(SyncError::VectorIndex)?;

    // Enrich local entries that are missing descriptions from @mcp.tool docstrings
    enrich_local_entries_from_doc_comments(paths, &mut index);

    let client = match reqwest::blocking::Client::builder()
        .user_agent("dmcp/1.0")
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return Ok(SyncResult {
                servers_indexed: 0,
                tools_indexed: 0,
                errors: vec![format!("Failed to build HTTP client: {}", e)],
                kept: 0,
            });
        }
    };

    let fetches: Vec<Result<RegistryEmbeddings, String>> = list_sources(paths, true, true)
        .iter()
        .map(|(url, _scope)| {
            fetch_embeddings_from_registry(&client, url)
                .map_err(|e| format!("Warning: skipping {}: {}", url, e))
        })
        .collect();
    let reached_one = fetches.iter().any(|f| f.is_ok());
    let result = apply_fetches(&mut index, fetches);

    if reached_one {
        index.last_synced = Some(rfc3339_now());
    }
    index.save(&index_path).map_err(SyncError::VectorIndex)?;

    Ok(result)
}

/// Replace the index's registry entries with what the sources gave.
///
/// A source that could not be reached keeps what the last sync had: dispatch
/// syncs as JARVIS starts, and a JARVIS started at boot before the network was
/// up (2026-12-30) emptied the index, and semantic search with it, until the
/// next sync. Entries are not tagged with their source, so while one is
/// unreachable a server the others no longer list stays too; the next sync
/// that reaches every source drops it, as before.
fn apply_fetches(
    index: &mut VectorIndex,
    fetches: Vec<Result<RegistryEmbeddings, String>>,
) -> SyncResult {
    let unreachable = fetches.iter().any(|f| f.is_err());
    let previous: Vec<VectorEntry> = if unreachable {
        index
            .entries
            .iter()
            .filter(|e| e.source == "registry")
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    index.entries.retain(|e| e.source != "registry");

    let mut servers_indexed = 0usize;
    let mut tools_indexed = 0usize;
    let mut errors = Vec::new();
    for fetch in fetches {
        match fetch {
            Ok(fetched) => {
                for (server_id, new_entries, maybe_spec) in fetched {
                    // Adopt embedding spec from the first server that provides one
                    if index.embedding_spec.is_none() {
                        if let Some(spec) = maybe_spec {
                            index.embedding_spec = Some(spec);
                        }
                    }
                    let n_tools = new_entries.iter().filter(|e| e.tool_name.is_some()).count();
                    let n_server = new_entries.len() - n_tools;
                    servers_indexed += n_server;
                    tools_indexed += n_tools;
                    index.upsert_server_entries(&server_id, new_entries);
                }
            }
            Err(e) => errors.push(e),
        }
    }

    let refreshed: std::collections::HashSet<String> = index
        .entries
        .iter()
        .filter(|e| e.source == "registry")
        .map(|e| e.server_id.clone())
        .collect();
    let before = index.entries.len();
    index.entries.extend(
        previous
            .into_iter()
            .filter(|e| !refreshed.contains(&e.server_id)),
    );

    SyncResult {
        servers_indexed,
        tools_indexed,
        errors,
        kept: index.entries.len() - before,
    }
}

/// Fetch all servers with embeddings from one registry URL.
///
/// Returns a list of `(server_id, entries, embedding_spec)` tuples.
/// `embedding_spec` is derived from the embeddings block (model/version/dimensions).
type RegistryEmbeddings = Vec<(String, Vec<VectorEntry>, Option<EmbeddingSpec>)>;

fn fetch_embeddings_from_registry(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<RegistryEmbeddings, reqwest::Error> {
    let resp = client.get(url).send()?;
    if !resp.status().is_success() {
        return Err(resp.error_for_status().unwrap_err());
    }
    let registry: serde_json::Value = resp.json()?;
    Ok(embeddings_from_registry(&registry))
}

/// Map one registry document to the index entries it contributes. Split from the
/// fetch so the mapping — including the platform state each entry carries — is
/// exercised without a registry to talk to.
fn embeddings_from_registry(registry: &serde_json::Value) -> RegistryEmbeddings {
    let servers_array: Vec<serde_json::Value> = match registry.get("servers") {
        Some(s) if s.is_array() => s.as_array().unwrap().clone(),
        Some(s) if s.is_object() => s.as_object().unwrap().values().cloned().collect(),
        _ => return vec![],
    };

    let mut result = Vec::new();

    for server in servers_array {
        let embeddings = match server.get("embeddings") {
            Some(e) if !e.is_null() => e,
            _ => continue, // no embeddings — skip, still keyword-searchable
        };

        let server_id = match server.get("id").and_then(|i| i.as_str()) {
            Some(id) => id.to_string(),
            None => continue,
        };

        // Copied, not resolved: the index outlives the sync and can be carried
        // to another machine, so the host verdict belongs to search time. Read
        // through the one `platforms` reading so the vector surface cannot
        // disagree with the install gate about what an entry vouches for.
        let decl = crate::platform::platform_decl(&server);
        let platforms = decl.names().map(<[String]>::to_vec);
        let platforms_malformed = decl.is_malformed();

        // Copied, not interpreted, for the same reason as `platforms` above.
        // Only a literal `true` counts: the registry validator rejects any other
        // type, so anything else here came from a source that does not run that
        // gate, and reading a stray string as "fixture" would hide a real
        // server. Failing toward *showing* an entry is the safe direction.
        let fixture = server
            .get("fixture")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        let server_name = server
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("?")
            .to_string();

        let server_description = server
            .get("description")
            .and_then(|d| d.as_str())
            .map(String::from)
            .or_else(|| {
                server
                    .get("summary")
                    .and_then(|s| s.as_str())
                    .map(String::from)
            });

        // Extract embedding spec from this server's embeddings block
        let maybe_spec = {
            let model = embeddings.get("model").and_then(|m| m.as_str());
            let version = embeddings.get("version").and_then(|v| v.as_str());
            match (model, version) {
                (Some(m), Some(v)) => {
                    // Infer dimensions from server vector if present
                    let dims = embeddings
                        .get("server")
                        .and_then(|s| s.as_array())
                        .map(|a| a.len())
                        .or_else(|| {
                            embeddings
                                .get("tools")
                                .and_then(|t| t.as_object())
                                .and_then(|obj| obj.values().next())
                                .and_then(|v| v.as_array())
                                .map(|a| a.len())
                        })
                        .unwrap_or(0);
                    Some(EmbeddingSpec {
                        model: m.to_string(),
                        version: v.to_string(),
                        dimensions: dims,
                    })
                }
                _ => None,
            }
        };

        let mut entries = Vec::new();

        // Server-level vector
        if let Some(server_vec) = parse_vector(embeddings.get("server")) {
            entries.push(VectorEntry {
                server_id: server_id.clone(),
                server_name: server_name.clone(),
                server_description: server_description.clone(),
                tool_name: None,
                tool_description: None,
                parameter_schema: None,
                vector: server_vec,
                source: "registry".to_string(),
                platforms: platforms.clone(),
                platforms_malformed,
                fixture,
            });
        }

        // Tool-level vectors
        if let Some(tools_map) = embeddings.get("tools").and_then(|t| t.as_object()) {
            // Build lookup of tool details (description, params) from the tools array
            let tools_details: std::collections::HashMap<&str, &serde_json::Value> = server
                .get("tools")
                .and_then(|t| t.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| {
                            t.get("name").and_then(|n| n.as_str()).map(|name| (name, t))
                        })
                        .collect()
                })
                .unwrap_or_default();

            for (tool_name, tool_vec_val) in tools_map {
                let Some(tool_vec) = parse_vector(Some(tool_vec_val)) else {
                    continue;
                };
                let tool_info = tools_details.get(tool_name.as_str());
                let tool_description = tool_info
                    .and_then(|t| t.get("description"))
                    .and_then(|d| d.as_str())
                    .map(String::from);
                let parameter_schema = tool_info.and_then(|t| t.get("params")).cloned();

                entries.push(VectorEntry {
                    server_id: server_id.clone(),
                    server_name: server_name.clone(),
                    server_description: server_description.clone(),
                    tool_name: Some(tool_name.clone()),
                    tool_description,
                    parameter_schema,
                    vector: tool_vec,
                    source: "registry".to_string(),
                    platforms: platforms.clone(),
                    platforms_malformed,
                    fixture,
                });
            }
        }

        if !entries.is_empty() {
            result.push((server_id, entries, maybe_spec));
        }
    }

    result
}

fn parse_vector(val: Option<&serde_json::Value>) -> Option<Vec<f32>> {
    let arr = val.and_then(|v| v.as_array())?;
    let vec: Vec<f32> = arr
        .iter()
        .filter_map(|v| v.as_f64().map(|f| f as f32))
        .collect();
    if vec.is_empty() {
        None
    } else {
        Some(vec)
    }
}

/// Back-fill `server_description` (and `tool_description`) on `"local"` vector
/// entries that were stored without descriptions.
///
/// For each unique server ID in local entries that lacks a description, this
/// function:
/// 1. Looks up the server's install directory via the installed manifest.
/// 2. Scans that directory for Python files with `@mcp.tool` decorators.
/// 3. Uses the first docstring found as the `server_description` for all
///    entries belonging to that server.
/// 4. For tool-level entries, uses the matching per-tool docstring when one
///    exists.
fn enrich_local_entries_from_doc_comments(paths: &Paths, index: &mut VectorIndex) {
    use std::collections::HashMap;

    // Collect server IDs of local entries that are missing a description
    let servers_needing_enrichment: Vec<String> = {
        let mut seen: HashMap<&str, bool> = HashMap::new();
        for e in &index.entries {
            if e.source == "local" {
                let missing = e
                    .server_description
                    .as_deref()
                    .map(|s| s.is_empty())
                    .unwrap_or(true);
                seen.entry(&e.server_id)
                    .and_modify(|v| {
                        *v = *v && missing;
                    })
                    .or_insert(missing);
            }
        }
        seen.into_iter()
            .filter_map(|(id, needs)| if needs { Some(id.to_string()) } else { None })
            .collect()
    };

    if servers_needing_enrichment.is_empty() {
        return;
    }

    // For each server, resolve its install dir and parse doc comments
    for server_id in &servers_needing_enrichment {
        let install_dir = match crate::discovery::get_manifest_path(paths, server_id) {
            Some(p) => match p.parent().map(|p| p.to_path_buf()) {
                Some(d) => d,
                None => continue,
            },
            None => continue,
        };

        let tool_docs = doc_comments::extract_tool_docs(&install_dir);
        let server_desc = doc_comments::first_description(&tool_docs);

        if server_desc.is_none() {
            continue;
        }

        // Build a quick lookup: tool_name -> docstring
        let tool_doc_map: std::collections::HashMap<&str, &str> = tool_docs
            .iter()
            .filter_map(|d| d.docstring.as_deref().map(|ds| (d.tool_name.as_str(), ds)))
            .collect();

        // Patch entries for this server
        for entry in index.entries.iter_mut() {
            if entry.source != "local" || entry.server_id != *server_id {
                continue;
            }
            // Fill server description if still absent
            if entry
                .server_description
                .as_deref()
                .map(|s| s.is_empty())
                .unwrap_or(true)
            {
                entry.server_description = server_desc.clone();
            }
            // Fill tool description from per-tool docstring if absent
            if let Some(ref tool_name) = entry.tool_name.clone() {
                if entry
                    .tool_description
                    .as_deref()
                    .map(|s| s.is_empty())
                    .unwrap_or(true)
                {
                    if let Some(&doc) = tool_doc_map.get(tool_name.as_str()) {
                        entry.tool_description = Some(doc.to_string());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{foreign_platform, host_platform};

    fn registry(platforms: Option<serde_json::Value>) -> serde_json::Value {
        let mut server = serde_json::json!({
            "id": "com.example.mcp.thing",
            "name": "Thing",
            "summary": "Does a thing",
            "tools": [{"name": "do_thing", "description": "Do it"}],
            "embeddings": {
                "model": "test-embeddings",
                "version": "1",
                "server": [1.0, 0.0],
                "tools": {"do_thing": [0.0, 1.0]},
            },
        });
        if let Some(p) = platforms {
            server["platforms"] = p;
        }
        serde_json::json!({"servers": {"com.example.mcp.thing": server}})
    }

    fn entries(platforms: Option<serde_json::Value>) -> Vec<VectorEntry> {
        let mut fetched = embeddings_from_registry(&registry(platforms));
        assert_eq!(fetched.len(), 1);
        fetched.remove(0).1
    }

    /// The same one-server registry with whatever `fixture` the case wants,
    /// including a value the registry validator would have rejected.
    fn entries_with_fixture(flag: Option<serde_json::Value>) -> Vec<VectorEntry> {
        let mut doc = registry(None);
        if let Some(value) = flag {
            doc["servers"]["com.example.mcp.thing"]["fixture"] = value;
        }
        let mut fetched = embeddings_from_registry(&doc);
        assert_eq!(fetched.len(), 1);
        fetched.remove(0).1
    }

    /// Both levels carry the flag, for the same reason both carry `platforms`:
    /// a tool-level hit is the common case, so flagging only the server entry
    /// would let a fixture's tools go on ranking.
    #[test]
    fn every_entry_carries_the_fixture_flag() {
        let entries = entries_with_fixture(Some(serde_json::json!(true)));
        assert_eq!(
            entries.len(),
            2,
            "one server-level and one tool-level entry"
        );
        for e in &entries {
            assert!(e.fixture, "entry {:?} must carry the flag", e.tool_name);
        }
    }

    #[test]
    fn an_entry_without_the_flag_is_not_a_fixture() {
        for e in entries_with_fixture(None) {
            assert!(!e.fixture);
        }
        for e in entries_with_fixture(Some(serde_json::json!(false))) {
            assert!(!e.fixture);
        }
    }

    /// Only a literal `true` counts. The registry validator rejects every other
    /// type, so a value of another shape came from a source that does not run
    /// that gate — and reading `"true"` or `1` as "fixture" would hide a real
    /// server from every consumer query. Failing toward showing is the safe
    /// direction, the opposite of the platform rule, where a declaration that
    /// cannot be read must not read as "no restriction".
    #[test]
    fn a_non_boolean_flag_reads_as_not_a_fixture() {
        for value in [
            serde_json::json!("true"),
            serde_json::json!(1),
            serde_json::json!(null),
            serde_json::json!({"fixture": true}),
            serde_json::json!(["true"]),
        ] {
            for e in entries_with_fixture(Some(value.clone())) {
                assert!(!e.fixture, "{value} must not read as a fixture");
            }
        }
    }

    /// Both levels carry the declaration: a tool-level hit is the one the agent
    /// most often gets back, so marking only the server entry would leave the
    /// common case platform-blind.
    #[test]
    fn every_entry_carries_the_registry_platforms() {
        let entries = entries(Some(serde_json::json!([foreign_platform()])));
        assert_eq!(
            entries.len(),
            2,
            "one server-level and one tool-level entry"
        );
        for e in &entries {
            assert_eq!(
                e.platforms.as_deref(),
                Some([foreign_platform().to_string()].as_slice()),
                "entry {:?}",
                e.tool_name
            );
            assert!(!e.platforms_malformed);
        }
        assert!(entries.iter().any(|e| e.tool_name.is_none()));
        assert!(entries
            .iter()
            .any(|e| e.tool_name.as_deref() == Some("do_thing")));
    }

    /// An unreadable declaration is carried as such rather than dropped, so the
    /// search verdict matches what `browse` and the install gate say.
    #[test]
    fn a_malformed_declaration_is_carried_as_malformed() {
        for value in [
            serde_json::json!(host_platform()),
            serde_json::json!({"linux": true}),
            serde_json::json!([123]),
        ] {
            for e in entries(Some(value.clone())) {
                assert!(e.platforms_malformed, "{value} must be flagged");
                assert_eq!(e.platforms, None, "there is no readable list to carry");
                assert!(e.unsupported_on(host_platform()));
            }
        }
    }

    #[test]
    fn an_entry_without_platforms_stays_unrestricted() {
        for e in entries(None) {
            assert_eq!(e.platforms, None);
            assert!(!e.platforms_malformed);
            assert!(!e.unsupported_on(host_platform()));
        }
    }

    fn entry(server_id: &str, source: &str, vector: f32) -> VectorEntry {
        VectorEntry {
            server_id: server_id.to_string(),
            server_name: server_id.to_string(),
            server_description: None,
            tool_name: None,
            tool_description: None,
            parameter_schema: None,
            vector: vec![vector, 0.0],
            source: source.to_string(),
            platforms: None,
            platforms_malformed: false,
            fixture: false,
        }
    }

    fn fetched(server_id: &str, vector: f32) -> RegistryEmbeddings {
        vec![(
            server_id.to_string(),
            vec![entry(server_id, "registry", vector)],
            None,
        )]
    }

    fn last_sync() -> VectorIndex {
        VectorIndex {
            entries: vec![
                entry("a", "registry", 1.0),
                entry("b", "registry", 1.0),
                entry("mine", "local", 1.0),
            ],
            ..Default::default()
        }
    }

    fn vector_of(index: &VectorIndex, server_id: &str) -> Option<f32> {
        index
            .entries
            .iter()
            .find(|e| e.server_id == server_id)
            .map(|e| e.vector[0])
    }

    /// 2026-12-30: JARVIS started at boot before DNS worked, the sync reached
    /// no registry, and the index it saved was empty.
    #[test]
    fn no_source_reached_keeps_the_last_sync() {
        let mut index = last_sync();
        let result = apply_fetches(&mut index, vec![Err("down".into()), Err("down".into())]);
        assert_eq!(vector_of(&index, "a"), Some(1.0));
        assert_eq!(vector_of(&index, "b"), Some(1.0));
        assert_eq!(vector_of(&index, "mine"), Some(1.0));
        assert_eq!(result.kept, 2);
        assert_eq!(result.servers_indexed, 0);
        assert_eq!(result.errors.len(), 2);
    }

    #[test]
    fn a_source_reached_replaces_what_it_gives_and_the_rest_is_kept() {
        let mut index = last_sync();
        let result = apply_fetches(&mut index, vec![Ok(fetched("a", 2.0)), Err("down".into())]);
        assert_eq!(vector_of(&index, "a"), Some(2.0));
        assert_eq!(vector_of(&index, "b"), Some(1.0));
        assert_eq!(
            index.entries.iter().filter(|e| e.server_id == "a").count(),
            1
        );
        assert_eq!(result.kept, 1);
        assert_eq!(result.servers_indexed, 1);
    }

    #[test]
    fn every_source_reached_drops_what_none_lists() {
        let mut index = last_sync();
        let result = apply_fetches(&mut index, vec![Ok(fetched("a", 2.0)), Ok(Vec::new())]);
        assert_eq!(vector_of(&index, "a"), Some(2.0));
        assert_eq!(vector_of(&index, "b"), None);
        assert_eq!(vector_of(&index, "mine"), Some(1.0));
        assert_eq!(result.kept, 0);
    }

    #[test]
    fn a_sync_that_reached_nothing_leaves_the_saved_index_and_its_date() {
        let n = std::process::id();
        let root = std::env::temp_dir().join(format!("dmcp-sync-keeps-{}", n));
        let paths = Paths {
            user_sources: root.join("user/sources.list"),
            user_install_dir: root.join("user/installed"),
            system_sources: root.join("system/sources.list"),
            system_install_dir: root.join("system/installed"),
            vector_index_dir: root.join("vector"),
        };
        std::fs::create_dir_all(root.join("user")).unwrap();
        std::fs::create_dir_all(root.join("system")).unwrap();
        // Port 9 (discard) refuses at once on loopback: a source that is down.
        std::fs::write(&paths.user_sources, "http://127.0.0.1:9/registry.json\n").unwrap();
        std::fs::write(&paths.system_sources, "").unwrap();
        let saved = VectorIndex {
            last_synced: Some("2026-12-29T18:52:10Z".to_string()),
            ..last_sync()
        };
        saved.save(&paths.vector_index_path()).unwrap();

        let result = sync_index(&paths).unwrap();
        let index = VectorIndex::load(&paths.vector_index_path()).unwrap();
        let _ = std::fs::remove_dir_all(&root);

        assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
        assert_eq!(result.kept, 2);
        assert_eq!(vector_of(&index, "a"), Some(1.0));
        assert_eq!(vector_of(&index, "b"), Some(1.0));
        assert_eq!(index.last_synced.as_deref(), Some("2026-12-29T18:52:10Z"));
    }
}
