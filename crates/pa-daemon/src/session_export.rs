//! Session export commands: the worker-side handlers for `export_html` and `export_jsonl`
//! (TS `session.exportToHtml` / `exportToJsonl`). The HTML file is built by pa-core's
//! exporter (the embedded template plus the session data); the JSONL export is the current
//! branch re-chained into a linear file.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use crate::engine::SessionEngine;
use crate::protocol::{response_failure, response_success, DaemonResponse};
use crate::worker::SessionCore;

/// The `export_*` command set: the engine (system prompt), the session store
/// (entries), the settings dirs (theme resolution), the session cwd.
pub(crate) struct ExportCommands {
    engine: Arc<dyn SessionEngine>,
    core: Arc<Mutex<SessionCore>>,
    agent_dir: PathBuf,
}

impl ExportCommands {
    pub(crate) fn new(
        engine: Arc<dyn SessionEngine>,
        core: Arc<Mutex<SessionCore>>,
        agent_dir: PathBuf,
    ) -> Self {
        ExportCommands {
            engine,
            core,
            agent_dir,
        }
    }

    /// `export_html`: render the session to a standalone HTML file; the
    /// response carries the written path (TS `{ path }`).
    pub(crate) async fn export_html(&self, payload: &Value) -> DaemonResponse {
        let output_path = payload
            .get("outputPath")
            .and_then(Value::as_str)
            .map(str::to_string);
        match self.export_html_impl(output_path.as_deref()).await {
            Ok(path) => response_success(None, "export_html", Some(json!({ "path": path }))),
            Err(error) => response_failure(None, "export_html", &format!("{error:#}"), None),
        }
    }

    async fn export_html_impl(&self, output_path: Option<&str>) -> Result<String> {
        // The store snapshot under the core lock: the std guard is not `Send`, so the
        // engine reads below await outside the lock.
        let (header, entries, leaf_id, session_file, cwd) = {
            let core = self.core.lock().unwrap();
            let store = core
                .store
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("Session is still initializing"))?;
            let cwd = if core.cwd.is_empty() {
                std::env::current_dir().unwrap_or_default()
            } else {
                PathBuf::from(&core.cwd)
            };
            let header = serde_json::to_value(&store.header)?;
            let header = match header {
                Value::Object(map) => {
                    // The export's header is the `type: "session"` file line, not just
                    // the typed struct.
                    let mut with_type = serde_json::Map::new();
                    with_type.insert("type".to_string(), Value::String("session".to_string()));
                    with_type.extend(map);
                    Value::Object(with_type)
                }
                other => other,
            };
            let entries: Vec<Value> = store
                .entries()
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, serde_json::Error>>()
                .context("serializing session entries")?;
            (
                header,
                entries,
                store.leaf_id().map(str::to_string),
                store.path.clone(),
                cwd,
            )
        };
        // The tools read comes first: an absent session builds here (the TS state
        // exists from create), so the prompt read below then sees it too.
        let tools = self.engine.export_tools().await;
        let rendered_tools = self.engine.export_rendered_tools(&entries).await;
        let data = pa_core::export_html::SessionExportData {
            header,
            entries,
            leaf_id,
            system_prompt: self.engine.export_system_prompt().await,
            tools,
            rendered_tools,
        };
        let agent_dir = self.agent_dir.clone();
        let output = output_path.map(str::to_string);
        tokio::task::spawn_blocking(move || {
            pa_core::export_html::export_session_to_html_in_cwd(
                &data,
                None,
                Some(&cwd),
                &agent_dir,
                &session_file,
                output.as_deref(),
            )
        })
        .await
        .context("export_html task join failed")?
    }

    /// `export_jsonl`: the current branch re-chained linearly into a JSONL
    /// file; the response carries the resolved path (TS `{ path }`).
    pub(crate) async fn export_jsonl(&self, payload: &Value) -> DaemonResponse {
        let output_path = payload
            .get("outputPath")
            .and_then(Value::as_str)
            .map(str::to_string);
        match self.export_jsonl_impl(output_path.as_deref()).await {
            Ok(path) => response_success(None, "export_jsonl", Some(json!({ "path": path }))),
            Err(error) => response_failure(None, "export_jsonl", &format!("{error:#}"), None),
        }
    }

    async fn export_jsonl_impl(&self, output_path: Option<&str>) -> Result<String> {
        let (source, file_path, body) = self.jsonl_export_body(output_path)?;
        tokio::task::spawn_blocking(move || -> Result<String> {
            pa_core::export_html::ensure_distinct_export_output(&source, &file_path)?;
            if let Some(parent) = file_path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::write(&file_path, body)
                .with_context(|| format!("writing {}", file_path.display()))?;
            Ok(file_path.to_string_lossy().into_owned())
        })
        .await?
    }

    /// The export body built under the core lock, with the source session
    /// path and the resolved output path; the file IO runs after the lock drops.
    fn jsonl_export_body(&self, output_path: Option<&str>) -> Result<(PathBuf, PathBuf, String)> {
        let core = self.core.lock().unwrap();
        let store = core
            .store
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Session is still initializing"))?;
        // A relative (or omitted) output path lands in the daemon process
        // cwd, like the TS `resolve` default.
        let cwd = if core.cwd.is_empty() {
            std::env::current_dir().unwrap_or_default()
        } else {
            PathBuf::from(&core.cwd)
        };
        let file_path = match output_path {
            Some(path) => {
                let absolute = Path::new(path);
                if absolute.is_absolute() {
                    absolute.to_path_buf()
                } else {
                    cwd.join(path)
                }
            }
            None => cwd.join(format!(
                "session-{}.jsonl",
                pa_core::session::manager::format_iso_now().replace([':', '.'], "-")
            )),
        };
        let header = json!({
            "type": "session",
            "version": pa_core::session::CURRENT_SESSION_VERSION,
            "id": store.session_id(),
            "timestamp": pa_core::session::manager::format_iso_now(),
            "cwd": core.cwd,
        });
        let mut lines = vec![serde_json::to_string(&header)?];
        // The branch walks root-to-leaf; parent ids re-chain linearly so
        // the exported file resumes as one straight session.
        let mut previous: Option<String> = None;
        for entry in store.branch() {
            let mut value = serde_json::to_value(entry)?;
            if let Some(map) = value.as_object_mut() {
                match previous.clone() {
                    Some(parent) => map.insert("parentId".to_string(), Value::String(parent)),
                    None => map.insert("parentId".to_string(), Value::Null),
                };
            }
            previous = value.get("id").and_then(Value::as_str).map(str::to_string);
            lines.push(serde_json::to_string(&value)?);
        }
        Ok((
            store.path.clone(),
            file_path,
            format!("{}\n", lines.join("\n")),
        ))
    }
}

/// The export's custom-tool renderer: resolves a tool by name against the
/// session's live registry. The Rust tool surface carries no render functions,
/// so the export falls back to the template's generic tool rendering.
pub(crate) struct ExportToolRenderer<'a> {
    /// The session's live tool registry (TS `getToolDefinition` source).
    pub tools: &'a [std::sync::Arc<dyn pa_agent::types::AgentTool>],
}

impl pa_core::export_html::ToolHtmlRenderer for ExportToolRenderer<'_> {
    fn render_call(&self, _tool_call_id: &str, tool_name: &str, _args: &Value) -> Option<String> {
        // Registry lookup first (TS `getToolDefinition`): an unregistered tool never
        // renders; a registered one has no render function.
        self.tools.iter().find(|tool| tool.name() == tool_name)?;
        None
    }

    fn render_result(
        &self,
        _tool_call_id: &str,
        tool_name: &str,
        _result: &[Value],
        _details: &Value,
        _is_error: bool,
    ) -> Option<pa_core::export_html::RenderedToolResult> {
        self.tools.iter().find(|tool| tool.name() == tool_name)?;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core_with_session(dir: &Path) -> SessionCore {
        let file = dir.join("sess.jsonl");
        std::fs::write(
            &file,
            concat!(
                r##"{"type":"session","id":"sess-1","version":3,"timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}"##,
                "\n",
                r##"{"type":"message","id":"e1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hi"}}"##,
                "\n",
                r##"{"type":"message","id":"e2","parentId":"e1","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"hello"}]}}"##,
                "\n",
            ),
        )
        .expect("write session file");
        let store = crate::session_store::SessionFile::open(&file).expect("open session");
        SessionCore::test_core(Some(store), dir.display().to_string())
    }

    #[tokio::test]
    async fn export_html_writes_the_session_data() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let core = Arc::new(Mutex::new(core_with_session(dir.path())));
        let engine: Arc<dyn SessionEngine> = Arc::new(crate::engine::ScriptedEngine::default());
        let exports = ExportCommands::new(engine, core, dir.path().join("agent"));
        let out = dir.path().join("export.html");
        let payload = json!({ "outputPath": out.display().to_string() });
        let response = exports.export_html(&payload).await;
        assert!(response.success, "export failed: {:?}", response.error);
        let path = response
            .data
            .as_ref()
            .and_then(|data| data.get("path"))
            .and_then(Value::as_str)
            .expect("path in response")
            .to_string();
        assert_eq!(path, out.display().to_string());
        let html = std::fs::read_to_string(&out).expect("read export");
        assert!(html.contains("Session Export"));
        assert!(html.contains("--accent:"));
    }

    #[tokio::test]
    async fn export_jsonl_rechains_the_branch() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let core = Arc::new(Mutex::new(core_with_session(dir.path())));
        let engine: Arc<dyn SessionEngine> = Arc::new(crate::engine::ScriptedEngine::default());
        let exports = ExportCommands::new(engine, core, dir.path().join("agent"));
        let response = exports.export_jsonl(&json!({})).await;
        assert!(response.success, "export failed: {:?}", response.error);
        let path = response
            .data
            .as_ref()
            .and_then(|data| data.get("path"))
            .and_then(Value::as_str)
            .expect("path in response")
            .to_string();
        let body = std::fs::read_to_string(&path).expect("read export");
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(lines.len(), 3);
        let header: Value = serde_json::from_str(lines[0]).expect("header line");
        assert_eq!(header["type"], "session");
        assert_eq!(header["id"], "sess-1");
        assert_eq!(header["cwd"], dir.path().display().to_string());
        let first: Value = serde_json::from_str(lines[1]).expect("first entry");
        assert_eq!(first["id"], "e1");
        assert_eq!(first["parentId"], Value::Null);
        let second: Value = serde_json::from_str(lines[2]).expect("second entry");
        assert_eq!(second["id"], "e2");
        assert_eq!(second["parentId"], "e1");
    }

    #[tokio::test]
    async fn export_requires_the_session_store() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mut core = core_with_session(dir.path());
        core.store = None;
        let engine: Arc<dyn SessionEngine> = Arc::new(crate::engine::ScriptedEngine::default());
        let exports =
            ExportCommands::new(engine, Arc::new(Mutex::new(core)), dir.path().join("agent"));
        let response = exports.export_html(&json!({})).await;
        assert!(!response.success);
        assert_eq!(
            response.error.as_deref(),
            Some("Session is still initializing")
        );
    }

    #[tokio::test]
    async fn export_html_resolves_settings_themes_array_and_falls_back_when_missing() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(
            agent_dir.join("my-dark.json"),
            r##"{
                "name": "my-dark",
                "colors": { "accent": "#13579b", "text": "" },
                "export": { "pageBg": "#0a0b0c" }
            }"##,
        )
        .expect("write custom theme");
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{"theme": "my-dark", "themes": ["my-dark.json"]}"#,
        )
        .expect("write settings");

        let core = Arc::new(Mutex::new(core_with_session(dir.path())));
        let engine: Arc<dyn SessionEngine> = Arc::new(crate::engine::ScriptedEngine::default());
        let exports = ExportCommands::new(engine, core, agent_dir.clone());
        let out = dir.path().join("custom.html");
        let response = exports
            .export_html(&json!({ "outputPath": out.display().to_string() }))
            .await;
        assert!(response.success, "export failed: {:?}", response.error);
        let html = std::fs::read_to_string(&out).expect("read export");
        assert!(html.contains("--accent: #13579b;"), "custom accent missing");
        assert!(
            html.contains("--exportPageBg: #0a0b0c;"),
            "custom pageBg missing"
        );

        std::fs::remove_file(agent_dir.join("my-dark.json")).expect("remove theme");
        let fallback_out = dir.path().join("fallback.html");
        let response = exports
            .export_html(&json!({ "outputPath": fallback_out.display().to_string() }))
            .await;
        assert!(
            response.success,
            "fallback export failed: {:?}",
            response.error
        );
        let fallback_html = std::fs::read_to_string(&fallback_out).expect("read fallback export");
        assert!(!fallback_html.contains("--accent: #13579b;"));
        assert!(fallback_html.contains("--exportPageBg:"));
    }
}
