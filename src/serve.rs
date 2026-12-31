//! dmcp as an MCP server.
//!
//! Exposes dmcp operations as MCP tools so LLMs (Cursor, Claude, etc.) can control dmcp.

use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, InitializeResult, ServerCapabilities};
use rmcp::transport::stdio;
use rmcp::{tool, tool_handler, tool_router, ServerHandler, ServiceExt};
use serde::Deserialize;
use std::sync::Arc;

use crate::orchestrator::{DispatchRequest, Orchestrator};
use crate::paths::Paths;
use crate::update::AssessedServer;

/// dmcp MCP server - exposes all dmcp operations as tools.
#[derive(Clone)]
pub struct DmcpServer {
    paths: Arc<Paths>,
    orchestrator: Arc<Orchestrator>,
    tool_router: ToolRouter<Self>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ListServersParams {
    #[serde(default)]
    user: bool,
    #[serde(default)]
    system: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ServerIdParam {
    id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct InstallParams {
    id: String,
    #[serde(default)]
    system: bool,
    #[serde(default)]
    no_setup: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ConfigSetParams {
    id: String,
    key: String,
    value: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct CallToolParams {
    id: String,
    tool: String,
    #[serde(default)]
    args: Option<serde_json::Value>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct DispatchTasksParams {
    tasks: Vec<crate::orchestrator::DispatchTask>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct GetTaskStatusParams {
    #[serde(default)]
    include_log: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct KillTaskParams {
    pid: u64,
}

/// What the agent-facing update path should do with an assessed server.
///
/// Split out from the tool body so the policy is unit-testable without an MCP
/// client or a network: the tool only fetches, decides, and formats.
#[derive(Debug)]
enum UpdateDecision {
    /// The registry stopped vouching for this server — dropped from the index
    /// or marked `removed`. Refreshing it would pull code the registry has
    /// disowned, so the only safe answer is "uninstall it".
    Disowned(String),
    /// Trust or platform policy blocks this particular refresh.
    Refuse(String),
    UpToDate,
    /// Apply the refresh; `warning` (deprecated/community tier) prefixes the
    /// success text so the agent sees the tier it just pulled from.
    Refresh {
        warning: Option<String>,
    },
}

/// Decide what `update_server` does with an assessed server.
///
/// The trust gate here is the human CLI gate, not `agent_trust_gate`: that gate
/// exists to stop an agent *adopting* a deprecated or unreviewed server it does
/// not have, and a refresh adopts nothing — a human already installed this id.
/// Refusing the refresh would pin the machine to the older manifest of a server
/// whose drift is often the very fix it needs. `removed` stays an absolute
/// refusal in both gates.
fn update_decision(assessed: &AssessedServer) -> UpdateDecision {
    let id = &assessed.report.id;
    if !assessed.in_registry {
        return UpdateDecision::Disowned(format!(
            "{} is no longer listed in any configured registry; not refreshed. \
             Its local copy still works, but nothing upstream vouches for it — \
             use uninstall_server to remove it.",
            id
        ));
    }
    if assessed.revoked {
        return UpdateDecision::Disowned(format!(
            "{} was REVOKED upstream (trustStatus \"removed\"); refusing to refresh it. \
             A revoked server is uninstalled, never updated — use uninstall_server.",
            id
        ));
    }
    if !assessed.report.update_available {
        return UpdateDecision::UpToDate;
    }
    // No `--ignore-platform` equivalent on the agent path: whether a server runs
    // on this host is a registry fact a human verifies and PRs back.
    if assessed.report.unsupported_on_host {
        return UpdateDecision::Refuse(format!(
            "Refusing to update {}: {}",
            id,
            assessed.report.platform_refusal()
        ));
    }
    match crate::update::trust_gate_for_update(&assessed.report.trust_status) {
        Ok(warning) => UpdateDecision::Refresh { warning },
        Err(e) => UpdateDecision::Refuse(format!("Refusing to update {}: {}", id, e)),
    }
}

#[tool_router]
impl DmcpServer {
    pub fn new(paths: Paths) -> Self {
        let paths = Arc::new(paths);
        let orchestrator = Arc::new(Orchestrator::new(Arc::clone(&paths)));
        Self {
            paths,
            orchestrator,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(
        description = "List installed MCP servers. Use user=true for user scope, system=true for system scope."
    )]
    async fn list_servers(
        &self,
        params: Parameters<ListServersParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let p = params.0;
        let user = p.user || !p.system;
        let system = p.system || !p.user;
        let servers = crate::list_servers(&self.paths, user, system, false);
        let json = serde_json::to_string_pretty(&servers).unwrap_or_default();
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(description = "Get detailed info for a server by ID")]
    async fn get_server_info(
        &self,
        params: Parameters<ServerIdParam>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let id = params.0.id;
        match crate::get_server(&self.paths, &id) {
            Some((manifest, scope)) => {
                let scope_str = if scope == crate::discovery::Scope::User {
                    "user"
                } else {
                    "system"
                };
                let mut out = serde_json::Map::new();
                out.insert(
                    "id".into(),
                    manifest.id.clone().unwrap_or(id.clone()).into(),
                );
                out.insert(
                    "name".into(),
                    manifest.name.clone().unwrap_or_default().into(),
                );
                out.insert(
                    "version".into(),
                    manifest.version.clone().unwrap_or_default().into(),
                );
                out.insert("scope".into(), scope_str.into());
                if let Some(ref t) = manifest.transports {
                    let types: Vec<String> = t
                        .iter()
                        .map(|x| match x {
                            crate::models::Transport::Stdio { .. } => "stdio",
                            crate::models::Transport::Sse { .. } => "sse",
                            crate::models::Transport::WebSocket { .. } => "websocket",
                        })
                        .map(String::from)
                        .collect();
                    out.insert(
                        "transports".into(),
                        serde_json::to_string_pretty(&types).unwrap().into(),
                    );
                    if let Some(e) = crate::transport::select(Some(t))
                        .ok()
                        .and_then(crate::models::Transport::execution)
                    {
                        out.insert("execution".into(), e.describe().into());
                    }
                }
                // Drift at the point of use (#39): the agent is about to call
                // this server, and this is where it can learn that a fixed
                // manifest exists upstream or that the registry revoked it.
                //
                // Best-effort by construction: a server's local metadata must
                // stay readable when no registry answers, so an unreachable or
                // unconfigured registry omits the three fields rather than
                // turning `get_server_info` into a failing call.
                if let Some(a) =
                    crate::update::assess_servers(&self.paths, std::slice::from_ref(&id))
                        .ok()
                        .and_then(|v| v.into_iter().next())
                {
                    out.insert("update_available".into(), a.report.update_available.into());
                    out.insert("revoked".into(), a.revoked.into());
                    out.insert("trust_status".into(), a.report.trust_status.into());
                }
                let json = serde_json::to_string_pretty(&out).unwrap_or_default();
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            None => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Server not found: {}",
                id
            ))])),
        }
    }

    #[tool(
        description = "Install an MCP server by ID from a configured registry. Installs official-tier servers by default; community-tier requires DMCP_AGENT_ALLOW_COMMUNITY."
    )]
    async fn install_server(
        &self,
        params: Parameters<InstallParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let p = params.0;
        match crate::fetch_server_from_registry(&self.paths, &p.id) {
            Ok(server) => {
                // Agent trust gate: the autonomous path installs official-tier
                // only unless a human-controlled env var opens it (TRUST-MODEL §2.2).
                let status = crate::install::trust_status(&server).to_string();
                let allow_community = crate::install::agent_allow_community_from_env();
                let mut notice = String::new();
                match crate::install::agent_trust_gate(&status, allow_community) {
                    crate::install::TrustGate::Deny(reason) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "Refused to install {}: {}",
                            p.id, reason
                        ))]));
                    }
                    crate::install::TrustGate::Warn(msg) => notice = format!(" ({})", msg),
                    crate::install::TrustGate::Allow => {}
                }
                let scope = if p.system {
                    crate::discovery::Scope::System
                } else {
                    crate::install::scope_from_registry_server(&server)
                };
                // No platform override on the agent path: whether a server runs
                // on this host is a registry fact a human verifies and PRs back,
                // not something an agent may decide to disregard.
                match crate::install::install(
                    &self.paths,
                    &p.id,
                    scope,
                    Some(server),
                    !p.no_setup,
                    false,
                ) {
                    Ok(()) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                        "Installed {}{}",
                        p.id, notice
                    ))])),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(
                        e.to_string(),
                    )])),
                }
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(
                e.to_string(),
            )])),
        }
    }

    #[tool(
        description = "Update an installed MCP server by ID: re-install it from its registry when the registry's manifest hash has drifted from the installed copy (a same-version fix counts). Refuses servers the registry revoked — uninstall those instead."
    )]
    async fn update_server(
        &self,
        params: Parameters<ServerIdParam>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let id = params.0.id;
        // One registry fetch, shared with the CLI's `dmcp update` path.
        let assessed = match crate::update::assess_servers(&self.paths, std::slice::from_ref(&id)) {
            Ok(a) => a,
            Err(e) => {
                return Ok(CallToolResult::error(vec![ContentBlock::text(
                    e.to_string(),
                )]))
            }
        };
        let Some(assessed) = assessed.into_iter().next() else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "Server not installed: {}",
                id
            ))]));
        };

        match update_decision(&assessed) {
            UpdateDecision::Disowned(msg) | UpdateDecision::Refuse(msg) => {
                Ok(CallToolResult::error(vec![ContentBlock::text(msg)]))
            }
            UpdateDecision::UpToDate => {
                Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                    "{} is already up to date (registry manifest hash matches the installed copy)",
                    id
                ))]))
            }
            UpdateDecision::Refresh { warning } => {
                let old = assessed.report.installed_hash.as_deref().unwrap_or("none");
                let new = assessed.report.registry_hash.as_deref().unwrap_or("none");
                // No platform override on the agent path, same as install_server.
                match crate::update::refresh_install(&self.paths, &id, assessed.scope, false) {
                    Ok(()) => {
                        let prefix = warning
                            .map(|w| format!("[warn] {}\n", w))
                            .unwrap_or_default();
                        Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                            "{}Updated {} ({} -> {})",
                            prefix, id, old, new
                        ))]))
                    }
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(
                        e.to_string(),
                    )])),
                }
            }
        }
    }

    #[tool(description = "Uninstall an MCP server by ID")]
    async fn uninstall_server(
        &self,
        params: Parameters<ServerIdParam>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let id = params.0.id;
        match crate::uninstall(&self.paths, &id) {
            Ok(()) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Uninstalled {}",
                id
            ))])),
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(
                e.to_string(),
            )])),
        }
    }

    #[tool(description = "Set a config value for a server. Key and value are strings.")]
    async fn set_config(
        &self,
        params: Parameters<ConfigSetParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let p = params.0;
        match crate::set_config_value(&self.paths, &p.id, &p.key, &p.value) {
            Ok(()) => Ok(CallToolResult::success(vec![ContentBlock::text(format!(
                "Set {} = {}",
                p.key, p.value
            ))])),
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(
                e.to_string(),
            )])),
        }
    }

    #[tool(description = "List tools available on an MCP server")]
    async fn list_server_tools(
        &self,
        params: Parameters<ServerIdParam>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let id = params.0.id;
        match crate::call::list_tools(&self.paths, &id).await {
            Ok(tools) => {
                let out: Vec<serde_json::Value> = tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "name": t.name,
                            "description": t.description,
                            "inputSchema": t.input_schema
                        })
                    })
                    .collect();
                let json = serde_json::to_string_pretty(&out).unwrap_or_default();
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(
                e.to_string(),
            )])),
        }
    }

    #[tool(description = "Call a tool on an MCP server. Args is optional JSON object.")]
    async fn call_server_tool(
        &self,
        params: Parameters<CallToolParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let p = params.0;
        match crate::call::call_tool(&self.paths, &p.id, &p.tool, p.args).await {
            Ok(result) => Ok(result),
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(
                e.to_string(),
            )])),
        }
    }

    #[tool(
        description = "Dispatch multiple MCP tool calls concurrently. Returns PIDs for tracking. Use get_task_status to poll results, kill_task to abort."
    )]
    async fn dispatch_tasks(
        &self,
        params: Parameters<DispatchTasksParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let req = DispatchRequest {
            tasks: params.0.tasks,
        };
        match self.orchestrator.dispatch_tasks(req).await {
            Ok(pids) => {
                let json = serde_json::to_string_pretty(&serde_json::json!({ "pids": pids }))
                    .unwrap_or_default();
                Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
        }
    }

    #[tool(
        description = "Get completed/failed tasks since last call. Set include_log=true for rolling 20-entry log window."
    )]
    async fn get_task_status(
        &self,
        params: Parameters<GetTaskStatusParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let include_log = params.0.include_log;
        let status = self.orchestrator.get_task_status(include_log).await;
        let json = serde_json::to_string_pretty(&status).unwrap_or_default();
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(description = "Kill a dispatched task by PID.")]
    async fn kill_task(
        &self,
        params: Parameters<KillTaskParams>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let pid = params.0.pid;
        match self.orchestrator.kill_task(pid).await {
            Ok(killed) => {
                let msg = if killed {
                    format!("Task {} killed", pid)
                } else {
                    format!("Task {} not found (already completed or invalid)", pid)
                };
                Ok(CallToolResult::success(vec![ContentBlock::text(msg)]))
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
        }
    }
}

// rmcp 3 builds a fresh router per request unless told to use the one
// `new` built.
#[tool_handler(router = self.tool_router)]
impl ServerHandler for DmcpServer {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "dmcp is an MCP server manager. Use these tools to list, install, update, uninstall, \
             configure, and run MCP servers. You can also list and call tools on installed servers. \
             get_server_info reports update_available and revoked for an installed server: if a call to a \
             server with update_available=true fails, run update_server once and retry; a revoked server \
             should be uninstalled, not updated. \
             For concurrent multitasking: dispatch_tasks spawns multiple tool calls in parallel and returns PIDs; \
             get_task_status returns completed/failed results; kill_task aborts a task by PID. \
             A system-scope server's tools need root, so calling one asks the user to authenticate and the call \
             does not return until they do: prefer dispatch_tasks for it, so you get a PID immediately and poll \
             with get_task_status instead of blocking. If the result says elevation was not granted, the user \
             declined or this session cannot prompt at all - report that and do not retry in a loop.",
        )
    }
}

/// Run dmcp as an MCP server (stdio transport).
pub fn run(paths: &Paths) -> Result<(), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let server = DmcpServer::new(paths.clone());
        let service = server.serve(stdio()).await?;
        service.waiting().await?;
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Agent-confinement invariant — see docs/TRUST-MODEL.md §2.2 (mcp-registry).
    //
    // Project-JARVIS reaches dmcp only through this MCP surface, and it must NOT
    // be able to widen the set of sources it can install from. Two locks:
    //   1. no tool mutates the source list (sources.list);
    //   2. install_server is id-only — no url/path/source — so the agent can only
    //      install servers a human already trusted by configuring a registry.
    // These tests introspect the actual generated tool router, so they catch a
    // regression the moment a tool or field is added. If a change here is
    // intended, update these lists AND TRUST-MODEL.md deliberately.

    #[test]
    fn serve_surface_has_no_source_mutation_tool() {
        let allowed = [
            "list_servers",
            "get_server_info",
            "install_server",
            "update_server",
            "uninstall_server",
            "set_config",
            "list_server_tools",
            "call_server_tool",
            "dispatch_tasks",
            "get_task_status",
            "kill_task",
        ];
        for tool in DmcpServer::tool_router().list_all() {
            let name = tool.name.as_ref();
            assert!(
                allowed.contains(&name),
                "unexpected MCP tool '{name}' on the serve surface; if it can reach \
                 the source list it breaks agent confinement (TRUST-MODEL.md §2.2)"
            );
            let lower = name.to_lowercase();
            assert!(
                !lower.contains("source") && !lower.contains("registr"),
                "tool '{name}' looks like it manages sources; confinement forbids it"
            );
        }
    }

    /// Assert a tool exists and names its target by id, never by a location the
    /// agent could point anywhere.
    fn assert_tool_is_id_only(name: &str, params_type: &str) {
        let router = DmcpServer::tool_router();
        let tool = router
            .get(name)
            .unwrap_or_else(|| panic!("{name} tool must exist on the serve surface"));
        let props = tool
            .input_schema
            .get("properties")
            .and_then(|p| p.as_object())
            .unwrap_or_else(|| panic!("{name} input schema must list properties"));
        for forbidden in [
            "url", "uri", "path", "source", "manifest", "endpoint", "registry",
        ] {
            assert!(
                !props.contains_key(forbidden),
                "{params_type} gained a '{forbidden}' field — the agent could fetch \
                 from an arbitrary location, breaking source confinement"
            );
        }
        assert!(props.contains_key("id"), "{name} must act by id");
    }

    #[test]
    fn install_server_tool_is_id_only() {
        assert_tool_is_id_only("install_server", "InstallParams");
    }

    /// update_server re-installs from the registry, so it is exactly as capable
    /// of escaping source confinement as install_server. Same lock.
    #[test]
    fn update_server_tool_is_id_only() {
        assert_tool_is_id_only("update_server", "ServerIdParam");
    }

    // ---- update_server decision policy ------------------------------------
    //
    // The tool body is fetch → decide → format; these pin the decide step. All
    // offline: `assess` is pure, and the fixture-backed test below reads its
    // registry through a `file://` source (the pattern from update.rs tests).

    use crate::discovery::Scope;
    use crate::platform::PlatformDecl;
    use crate::update::{assess, assess_servers, RegistryEntryInfo};

    fn entry(trust: &str, hash: &str) -> RegistryEntryInfo {
        RegistryEntryInfo {
            manifest_sha256: Some(hash.to_string()),
            setup_sha256: None,
            trust_status: trust.to_string(),
            platforms: PlatformDecl::Absent,
        }
    }

    #[test]
    fn revoked_server_is_never_refreshed() {
        let e = entry("removed", "NEW");
        let a = assess("s", Some("OLD".into()), None, Some(&e), Scope::User);
        match update_decision(&a) {
            UpdateDecision::Disowned(msg) => {
                assert!(msg.contains("REVOKED"), "{msg}");
                assert!(
                    msg.contains("uninstall_server"),
                    "the refusal must point at the remedy: {msg}"
                );
            }
            other => panic!("a revoked server must never be refreshed: {other:?}"),
        }
    }

    #[test]
    fn server_gone_from_the_registry_is_not_refreshed() {
        let a = assess("s", Some("OLD".into()), None, None, Scope::User);
        match update_decision(&a) {
            UpdateDecision::Disowned(msg) => assert!(msg.contains("uninstall_server"), "{msg}"),
            other => panic!("nothing upstream to refresh from: {other:?}"),
        }
    }

    #[test]
    fn deprecated_server_updates_with_a_warning() {
        let e = entry("deprecated", "NEW");
        let a = assess("s", Some("OLD".into()), None, Some(&e), Scope::User);
        match update_decision(&a) {
            UpdateDecision::Refresh { warning } => assert!(
                warning.is_some_and(|w| w.contains("deprecated")),
                "a deprecated refresh proceeds, but says so"
            ),
            other => panic!("deprecated warns and proceeds: {other:?}"),
        }
    }

    #[test]
    fn official_server_updates_without_a_warning() {
        let e = entry("official", "NEW");
        let a = assess("s", Some("OLD".into()), None, Some(&e), Scope::User);
        assert!(matches!(
            update_decision(&a),
            UpdateDecision::Refresh { warning: None }
        ));
    }

    #[test]
    fn matching_hashes_are_a_no_op() {
        let e = entry("official", "SAME");
        let a = assess("s", Some("SAME".into()), None, Some(&e), Scope::User);
        assert!(matches!(update_decision(&a), UpdateDecision::UpToDate));
    }

    /// The agent path has no `--ignore-platform`: a host the registry stopped
    /// vouching for refuses here, it does not fall through to the install gate.
    #[test]
    fn a_host_the_registry_does_not_vouch_for_is_refused() {
        let e = RegistryEntryInfo {
            manifest_sha256: Some("NEW".into()),
            setup_sha256: None,
            trust_status: "official".into(),
            platforms: PlatformDecl::Declared(
                vec![crate::platform::foreign_platform().to_string()],
            ),
        };
        let a = assess("s", Some("OLD".into()), None, Some(&e), Scope::User);
        match update_decision(&a) {
            UpdateDecision::Refuse(msg) => assert!(msg.contains("--ignore-platform"), "{msg}"),
            other => panic!("an unvouched host must refuse on the agent path: {other:?}"),
        }
    }

    /// End-to-end offline: a real install tree + a `file://` registry, through
    /// the same `assess_servers` fetch the tool runs. Proves the wiring, not
    /// just the policy — and that assessing a revoked server touches nothing.
    #[test]
    fn revoked_fixture_refuses_without_touching_the_install_tree() {
        let tree = crate::update::tests::TempTree::new();
        let paths = tree.paths();
        crate::update::tests::install_fake_server(&paths, "s", "OLD");
        crate::update::tests::write_registry(
            &paths,
            &serde_json::json!({
                "servers": {"s": {"id": "s", "trustStatus": "removed",
                    "integrity": {"manifestSha256": "NEW"}}}
            }),
        );

        let manifest_path = paths.user_install_dir().join("s/manifest.json");
        let before = std::fs::read_to_string(&manifest_path).unwrap();

        let assessed = assess_servers(&paths, &["s".to_string()]).unwrap();
        assert!(matches!(
            update_decision(&assessed[0]),
            UpdateDecision::Disowned(_)
        ));
        assert_eq!(before, std::fs::read_to_string(&manifest_path).unwrap());
    }

    /// The same fixture path `get_server_info` uses for its drift fields.
    #[test]
    fn drift_fields_come_from_a_live_registry_read() {
        let tree = crate::update::tests::TempTree::new();
        let paths = tree.paths();
        crate::update::tests::install_fake_server(&paths, "s", "OLD");
        crate::update::tests::write_registry(
            &paths,
            &serde_json::json!({
                "servers": {"s": {"id": "s", "trustStatus": "official",
                    "integrity": {"manifestSha256": "NEW"}}}
            }),
        );

        let a = assess_servers(&paths, &["s".to_string()]).unwrap();
        let a = &a[0];
        assert!(a.report.update_available);
        assert!(!a.revoked);
        assert_eq!(a.report.trust_status, "official");
    }

    /// No sources configured is the common offline case; `get_server_info` must
    /// still answer, just without the drift fields.
    #[test]
    fn drift_fields_are_omitted_when_no_registry_answers() {
        let tree = crate::update::tests::TempTree::new();
        let paths = tree.paths();
        crate::update::tests::install_fake_server(&paths, "s", "OLD");
        assert!(
            assess_servers(&paths, &["s".to_string()]).is_err(),
            "with no sources the fetch fails — get_server_info drops the fields \
             instead of failing the call"
        );
    }
}
