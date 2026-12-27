//! Session HTML export: the standalone viewer file a session export
//! produces. The template (see `assets/export-html/NOTICE.md`) is
//! embedded verbatim; the session data rides inside as a base64 JSON
//! blob the template renders client-side.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Result};
use base64::Engine as _;
use serde::Serialize;
use serde_json::Value;

use crate::session::manager::SessionManager;
use pa_types::session::FileEntry;

use self::theme::resolve_export_theme_for_export;
pub use self::theme::resolved_theme_paths;

pub mod ansi_to_html;
mod theme;
pub mod tool_render;

pub use self::tool_render::{
    pre_render_custom_tools, RenderedToolHtml, RenderedToolResult, ToolHtmlRenderer,
};

/// The app name in generated export file names.
pub const EXPORT_APP_NAME: &str = "prime-agent";

const TEMPLATE_HTML: &str = include_str!("../../assets/export-html/template.html");
const TEMPLATE_CSS: &str = include_str!("../../assets/export-html/template.css");
const TEMPLATE_JS: &str = include_str!("../../assets/export-html/template.js");
const MARKED_JS: &str = include_str!("../../assets/export-html/vendor/marked.min.js");
const HIGHLIGHT_JS: &str = include_str!("../../assets/export-html/vendor/highlight.min.js");

/// The session data embedded into an exported file; field names are the template's wire contract.
/// Absent optional sections serialize to `null`, which the template treats as "not present".
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionExportData {
    /// The session header entry (`type: "session"` line), as written.
    pub header: Value,
    /// Every non-header entry in file order, as written.
    pub entries: Vec<Value>,
    /// The current leaf entry id (the exported tree's default position).
    pub leaf_id: Option<String>,
    /// The session's assembled system prompt, when the exporter knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// The session's registered tools (`name`/`description`/`parameters`),
    /// when the exporter knows them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    /// Pre-rendered HTML for custom tool calls/results, keyed by tool-call id; the template falls
    /// back to its generic rendering for entries without one. Omitted (not `null`) like TS
    /// `JSON.stringify` drops undefined.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rendered_tools: Option<Value>,
}

fn session_basename(session_file: &Path) -> String {
    let name = session_file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match name.strip_suffix(".jsonl") {
        Some(stripped) => stripped.to_string(),
        None => name,
    }
}

#[must_use]
pub fn default_html_output_path(session_file: &Path) -> String {
    format!(
        "{EXPORT_APP_NAME}-session-{}.html",
        session_basename(session_file)
    )
}

/// Fill the export template: the CSS block, the inline scripts, and the
/// base64 session data.
fn generate_html(data: &SessionExportData, theme: &theme::ExportTheme) -> String {
    let session_data = serde_json::to_string(data).unwrap_or_default();
    let session_data = base64::engine::general_purpose::STANDARD.encode(session_data);
    let css = TEMPLATE_CSS
        .replacen("{{THEME_VARS}}", &theme.theme_vars, 1)
        .replacen("{{BODY_BG}}", &theme.body_bg, 1)
        .replacen("{{CONTAINER_BG}}", &theme.container_bg, 1)
        .replacen("{{INFO_BG}}", &theme.info_bg, 1);
    TEMPLATE_HTML
        .replacen("{{CSS}}", &css, 1)
        .replacen("{{JS}}", TEMPLATE_JS, 1)
        .replacen("{{SESSION_DATA}}", &session_data, 1)
        .replacen("{{MARKED_JS}}", MARKED_JS, 1)
        .replacen("{{HIGHLIGHT_JS}}", HIGHLIGHT_JS, 1)
}

#[cfg(windows)]
fn windows_file_identity(path: &Path) -> Option<(u32, u32, u32)> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    // Win32 API symbol name.
    #[allow(non_snake_case)]
    extern "system" {
        fn GetFileInformationByHandle(file: *mut c_void, info: *mut ByHandleFileInformation)
            -> i32;
    }

    let file = std::fs::File::open(path).ok()?;
    let mut info = ByHandleFileInformation::default();
    // SAFETY: `file` holds a live OS file handle and `info` is a valid, initialized struct.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), &raw mut info) };
    if ok == 0 {
        return None;
    }
    Some((
        info.volume_serial_number,
        info.file_index_high,
        info.file_index_low,
    ))
}

/// Resolve a path component-by-component, canonicalizing every prefix that
/// exists on disk before evaluating any subsequent `..`.
///
/// This handles both `<symlink>/../<name>` (canonicalizing `<symlink>` before
/// popping `..` so a distinct target directory is allowed) and
/// `<missing-dir>/../<name>` (popping `<missing-dir>` lexically so a later
/// `create_dir_all` + write cannot resolve back onto the source file).
fn resolve_path_with_existing_prefixes(path: &Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};

    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
    };
    let mut resolved = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !resolved.pop() {
                    resolved.push(component.as_os_str());
                } else if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
            other => {
                resolved.push(other.as_os_str());
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
        }
    }
    resolved
}

fn resolved_paths_match(source: &Path, output: &Path) -> bool {
    let src = resolve_path_with_existing_prefixes(source);
    let out = resolve_path_with_existing_prefixes(output);
    #[cfg(windows)]
    {
        src.to_string_lossy()
            .eq_ignore_ascii_case(&out.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        src == out
    }
}

/// Check whether `source` and `output` refer to the same underlying file
/// (through relative spelling, symlinks, hardlinks, or missing-parent `..` aliases).
fn paths_refer_to_same_file(source: &Path, output: &Path) -> bool {
    if source.as_os_str().is_empty() || output.as_os_str().is_empty() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(src_meta), Ok(out_meta)) = (std::fs::metadata(source), std::fs::metadata(output))
        {
            return src_meta.dev() == out_meta.dev() && src_meta.ino() == out_meta.ino();
        }
    }
    #[cfg(windows)]
    {
        if let (Some(src_id), Some(out_id)) =
            (windows_file_identity(source), windows_file_identity(output))
        {
            if src_id == out_id && src_id != (0, 0, 0) {
                return true;
            }
        }
    }
    if let (Ok(src_canon), Ok(out_canon)) =
        (std::fs::canonicalize(source), std::fs::canonicalize(output))
    {
        return src_canon == out_canon;
    }
    resolved_paths_match(source, output)
}

/// Refuse an export whose destination resolves to the source session file so
/// exporting cannot truncate or overwrite the session log in place.
///
/// # Errors
///
/// Returns an error when `output` resolves to the same file as `source`.
pub fn ensure_distinct_export_output(source: &Path, output: &Path) -> Result<()> {
    if paths_refer_to_same_file(source, output) {
        bail!(
            "Export output path cannot overwrite the source session file: {}",
            source.display()
        );
    }
    Ok(())
}

/// Write the export file and return the output path as the caller will
/// report it (the given path verbatim, or the default name).
fn write_export(html: &str, session_file: &Path, output_path: Option<&str>) -> Result<String> {
    let output = output_path.map_or_else(|| default_html_output_path(session_file), str::to_string);
    ensure_distinct_export_output(session_file, Path::new(&output))?;
    std::fs::write(&output, html)?;
    Ok(output)
}

/// Export a session to HTML (the daemon worker's `export_html` command).
///
/// `theme_name` is resolved against `agent_dir`; `session_file` names the default
/// output file; a given `output_path` is used verbatim.
///
/// # Errors
///
/// Returns an error when the configured theme cannot be resolved or the export file
/// cannot be written.
pub fn export_session_to_html(
    data: &SessionExportData,
    theme_name: Option<&str>,
    agent_dir: &Path,
    session_file: &Path,
    output_path: Option<&str>,
) -> Result<String> {
    export_session_to_html_in_cwd(data, theme_name, None, agent_dir, session_file, output_path)
}

/// Export a session to HTML while resolving project and global configured themes
/// against `cwd` and `agent_dir`, falling back cleanly to the default theme if a
/// configured custom theme is missing or unreadable.
///
/// # Errors
///
/// Returns an error when the default fallback theme cannot be loaded or the export
/// file cannot be written.
pub fn export_session_to_html_in_cwd(
    data: &SessionExportData,
    theme_name: Option<&str>,
    cwd: Option<&Path>,
    agent_dir: &Path,
    session_file: &Path,
    output_path: Option<&str>,
) -> Result<String> {
    let theme = resolve_export_theme_for_export(theme_name, cwd, agent_dir, &[], true)?;
    let html = generate_html(data, &theme);
    write_export(&html, session_file, output_path)
}

/// Export an arbitrary session file to HTML (the CLI `session export` command). Loads
/// the file exactly like a session open (repair and migration included), so the
/// exported data is what a resume would see.
///
/// # Errors
///
/// Returns an error when the input file cannot be loaded or migrated, the default
/// fallback theme cannot be loaded, or the file cannot be written.
pub fn export_from_file(
    input_path: &Path,
    output_path: Option<&str>,
    agent_dir: &Path,
) -> Result<String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    export_from_file_with_options(input_path, output_path, &cwd, agent_dir, &[], true)
}

/// Export an arbitrary session file to HTML with explicit working directory and
/// theme search options.
///
/// # Errors
///
/// Returns an error when the input file cannot be loaded or migrated, the default
/// fallback theme cannot be loaded, or the file cannot be written.
pub fn export_from_file_with_options(
    input_path: &Path,
    output_path: Option<&str>,
    cwd: &Path,
    agent_dir: &Path,
    extra_theme_paths: &[PathBuf],
    include_configured_themes: bool,
) -> Result<String> {
    if !input_path.exists() {
        bail!("File not found: {}", input_path.display());
    }
    let resolved_output =
        output_path.map_or_else(|| default_html_output_path(input_path), str::to_string);
    ensure_distinct_export_output(input_path, Path::new(&resolved_output))?;
    let data = session_data_from_file(input_path)?;
    let theme = resolve_export_theme_for_export(
        None,
        Some(cwd),
        agent_dir,
        extra_theme_paths,
        include_configured_themes,
    )?;
    let html = generate_html(&data, &theme);
    write_export(&html, input_path, output_path)
}

/// The export's tools section: each tool's model-facing contract (name/description/JSON-schema
/// parameters).
pub fn tools_section(tools: &[Arc<dyn pa_agent::types::AgentTool>]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            serde_json::json!({
                "name": tool.name(),
                "description": tool.description(),
                "parameters": tool.parameters(),
            })
        })
        .collect()
}

fn session_data_from_file(input_path: &Path) -> Result<SessionExportData> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut manager = SessionManager::in_memory(&cwd);
    manager.set_session_file(input_path.to_path_buf(), None);
    let entries = manager.get_all_entries();
    let header = entries
        .iter()
        .find_map(|entry| match entry {
            FileEntry::Header { .. } => Some(serde_json::to_value(entry)),
            _ => None,
        })
        .transpose()?;
    let body: Vec<Value> = entries
        .iter()
        .filter(|entry| !matches!(entry, FileEntry::Header { .. }))
        .map(serde_json::to_value)
        .collect::<Result<_, serde_json::Error>>()?;
    let leaf_id = body
        .last()
        .and_then(|entry| entry.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(SessionExportData {
        header: header.unwrap_or(Value::Null),
        entries: body,
        leaf_id,
        system_prompt: None,
        tools: None,
        rendered_tools: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture_session(dir: &Path) -> std::path::PathBuf {
        let path = dir.join("fixture-session.jsonl");
        let mut file = std::fs::File::create(&path).expect("create fixture");
        writeln!(
            file,
            r#"{{"type":"session","id":"sess-1","version":3,"timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}}"#
        )
        .expect("write header");
        writeln!(
            file,
            r#"{{"type":"message","id":"e1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{{"role":"user","content":"hello"}}}}"#
        )
        .expect("write user message");
        writeln!(
            file,
            r#"{{"type":"message","id":"e2","parentId":"e1","timestamp":"2026-01-01T00:00:02.000Z","message":{{"role":"assistant","content":[{{"type":"text","text":"hi there"}}]}}}}"#
        )
        .expect("write assistant message");
        path
    }

    /// The embedded base64 session data decodes to the exact
    /// header/entries/leaf shape.
    #[test]
    fn export_from_file_shape() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let session = fixture_session(dir.path());
        let out = dir.path().join("out.html");
        let returned =
            export_from_file(&session, Some(out.to_str().unwrap()), &agent_dir).expect("export");
        assert_eq!(returned, out.to_string_lossy());
        let html = std::fs::read_to_string(&out).expect("read export");
        assert!(html.contains("Session Export"));
        assert!(html.contains("--accent: #7c6faf;"));
        assert!(html.contains("marked.min.js") || html.contains("marked"));
        let start = html
            .find("session-data\" type=\"application/json\">")
            .expect("session data element");
        let blob = &html[start + "session-data\" type=\"application/json\">".len()..];
        let blob = blob.split('<').next().expect("script end");
        let data: Value = serde_json::from_slice(
            &base64::engine::general_purpose::STANDARD
                .decode(blob.trim())
                .expect("valid base64"),
        )
        .expect("valid json");
        assert_eq!(data["header"]["type"], "session");
        assert_eq!(data["header"]["id"], "sess-1");
        assert_eq!(data["entries"].as_array().map(Vec::len), Some(2));
        assert_eq!(data["entries"][0]["message"]["role"], "user");
        assert_eq!(data["entries"][0]["message"]["content"], "hello");
        assert_eq!(data["entries"][1]["message"]["content"][0]["type"], "text");
        assert_eq!(data["leafId"], "e2");
        assert!(
            data.get("systemPrompt").is_none(),
            "absent sections are omitted: {data}"
        );
    }

    #[test]
    fn default_output_name() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let session = fixture_session(dir.path());
        let cwd = tempfile::TempDir::new().expect("cwd");
        let previous = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(cwd.path()).expect("chdir");
        let returned = export_from_file(&session, None, &agent_dir).expect("export");
        std::env::set_current_dir(previous).expect("restore cwd");
        assert_eq!(returned, "prime-agent-session-fixture-session.html");
        assert!(cwd.path().join(&returned).exists());
    }

    #[test]
    fn export_from_file_rejects_overwriting_source_via_same_relative_symlink_or_hardlink() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let session = fixture_session(dir.path());
        let original = std::fs::read(&session).expect("read original session");

        let err = export_from_file(&session, Some(session.to_str().unwrap()), &agent_dir)
            .expect_err("exact same path must fail");
        assert!(
            err.to_string()
                .contains("overwrite the source session file"),
            "{err}"
        );

        let dotted = dir.path().join(".").join("fixture-session.jsonl");
        let err = export_from_file(&session, Some(dotted.to_str().unwrap()), &agent_dir)
            .expect_err("relative alias to source must fail");
        assert!(
            err.to_string()
                .contains("overwrite the source session file"),
            "{err}"
        );

        #[cfg(unix)]
        {
            let link = dir.path().join("alias.html");
            std::os::unix::fs::symlink(&session, &link).expect("create symlink");
            let err = export_from_file(&session, Some(link.to_str().unwrap()), &agent_dir)
                .expect_err("symlink to source must fail");
            assert!(
                err.to_string()
                    .contains("overwrite the source session file"),
                "{err}"
            );

            let hard = dir.path().join("hardlink.html");
            std::fs::hard_link(&session, &hard).expect("create hardlink");
            let err = export_from_file(&session, Some(hard.to_str().unwrap()), &agent_dir)
                .expect_err("hardlink to source must fail");
            assert!(
                err.to_string()
                    .contains("overwrite the source session file"),
                "{err}"
            );
        }

        assert_eq!(std::fs::read(&session).expect("re-read"), original);
    }

    #[test]
    fn lexical_fallback_matches_equivalent_paths_and_allows_symlink_parent_traversal_to_new_file() {
        let base = Path::new("/nonexistent-export-check-dir/session.jsonl");
        let dotted = Path::new("/nonexistent-export-check-dir/./sub/../session.jsonl");
        let other = Path::new("/nonexistent-export-check-dir/session.html");
        assert!(resolved_paths_match(base, base));
        assert!(resolved_paths_match(base, dotted));
        assert!(!resolved_paths_match(base, other));

        let dir = tempfile::TempDir::new().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let session = fixture_session(dir.path());

        // Missing directory followed by `..` resolves back to the source file
        // once a caller runs `create_dir_all` on the parent and must be refused.
        let missing_parent_alias = dir
            .path()
            .join("missing-dir")
            .join("..")
            .join("fixture-session.jsonl");
        assert!(
            paths_refer_to_same_file(&session, &missing_parent_alias),
            "missing-dir/../source must be detected as an alias to source"
        );
        let err = ensure_distinct_export_output(&session, &missing_parent_alias)
            .expect_err("missing-dir/../source must be refused");
        assert!(
            err.to_string()
                .contains("overwrite the source session file"),
            "{err}"
        );

        // A nonexistent output under `<symlink>/../<same-name>` resolves to a
        // different directory than the source and must not be falsely rejected.
        #[cfg(unix)]
        {
            let other_root = dir.path().join("other");
            let other_sub = other_root.join("sub");
            std::fs::create_dir_all(&other_sub).expect("other sub");
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&other_sub, &link).expect("create dir symlink");
            let safe_output = link.join("..").join("fixture-session.jsonl");
            assert!(
                !paths_refer_to_same_file(&session, &safe_output),
                "nonexistent output reached via symlink/.. is a distinct file"
            );
            let exported =
                export_from_file(&session, Some(safe_output.to_str().unwrap()), &agent_dir)
                    .expect("export to distinct file via symlink/.. succeeds");
            assert!(Path::new(&exported).exists());
            assert!(other_root.join("fixture-session.jsonl").exists());
        }
    }

    /// A missing input file is the TS error, verbatim.
    #[test]
    fn missing_input_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let error = export_from_file(&dir.path().join("nope.jsonl"), None, &agent_dir)
            .expect_err("missing file must fail");
        assert!(
            error.to_string().starts_with("File not found:"),
            "unexpected: {error}"
        );
    }

    #[test]
    fn tools_section_wire_shape() {
        use pa_agent::types::{AgentTool, AgentToolResult};
        struct EchoTool {
            schema: serde_json::Value,
        }
        impl AgentTool for EchoTool {
            fn name(&self) -> &'static str {
                "echo"
            }
            fn description(&self) -> &'static str {
                "Echoes input."
            }
            fn parameters(&self) -> &serde_json::Value {
                &self.schema
            }
            fn execute(
                self: Arc<Self>,
                _id: String,
                _params: serde_json::Value,
                _signal: pa_agent::abort::AbortSignal,
                _on_update: pa_agent::types::AgentToolUpdateCallback,
            ) -> pa_agent::BoxFut<'static, anyhow::Result<AgentToolResult>> {
                unreachable!("no test executes the export registry")
            }
        }
        let tools: Vec<Arc<dyn AgentTool>> = vec![Arc::new(EchoTool {
            schema: serde_json::json!({
                "type": "object",
                "required": ["text"],
                "properties": { "text": { "type": "string" } },
            }),
        })];
        let section = tools_section(&tools);
        assert_eq!(
            serde_json::to_value(&section).unwrap(),
            serde_json::json!([{
                "name": "echo",
                "description": "Echoes input.",
                "parameters": {
                    "type": "object",
                    "required": ["text"],
                    "properties": { "text": { "type": "string" } },
                },
            }])
        );
    }

    /// Serializes with the template's wire keys (camelCase).
    #[test]
    fn export_data_wire_keys() {
        let data = SessionExportData {
            header: serde_json::json!({"type": "session", "id": "s"}),
            entries: vec![],
            leaf_id: None,
            system_prompt: Some("the prompt".to_string()),
            tools: None,
            rendered_tools: None,
        };
        let raw = serde_json::to_string(&data).expect("serialize");
        assert!(raw.contains("\"systemPrompt\":\"the prompt\""));
        assert!(raw.contains("\"leafId\":null"));
        // Absent optional sections are omitted, not null (TS JSON.stringify).
        assert!(!raw.contains("renderedTools"));
        assert!(!raw.contains("\"tools\""));
    }
}
