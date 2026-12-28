//! `prime-agent session export <file> [output]`: the HTML export of a saved
//! session file (the export itself is pa-core's `export_from_file`).

use crate::args::Args;

/// Run the export and print the TS output: the written path on success
/// (`Exported to: ...`), the error message on failure.
pub fn run(parsed: &Args, agent_dir: &std::path::Path) -> Result<i32, String> {
    let cwd = std::env::current_dir().unwrap_or_default();
    run_in_cwd(parsed, &cwd, agent_dir)
}

fn run_in_cwd(
    parsed: &Args,
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
) -> Result<i32, String> {
    let Some(input) = parsed.export.as_deref() else {
        return Err("--export requires a value".to_string());
    };
    let output = parsed.messages.first().map(String::as_str);
    let extra_theme_paths: Vec<std::path::PathBuf> = parsed
        .themes
        .iter()
        .map(|value| {
            let path = std::path::Path::new(value);
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            }
        })
        .collect();
    match pa_core::export_html::export_from_file_with_options(
        std::path::Path::new(input),
        output,
        cwd,
        agent_dir,
        &extra_theme_paths,
        !parsed.no_themes,
    ) {
        Ok(path) => {
            println!("Exported to: {path}");
            Ok(0)
        }
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed_with(export: Option<&str>, messages: &[&str]) -> Args {
        crate::args::parse_args(&{
            let mut args: Vec<String> = Vec::new();
            if let Some(export) = export {
                args.push(crate::args::INTERNAL_RUNTIME_COMMAND_MARKER.to_string());
                args.push("--export".to_string());
                args.push(export.to_string());
            }
            args.extend(messages.iter().map(std::string::ToString::to_string));
            args
        })
    }

    /// A fixture session exports to the requested output and the run prints the TS success line.
    #[test]
    fn exports_a_session_file() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let input = dir.path().join("s.jsonl");
        std::fs::write(
            &input,
            concat!(
                r##"{"type":"session","id":"s","version":3,"timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}"##,
                "\n",
                r##"{"type":"message","id":"e1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hi"}}"##,
                "\n",
            ),
        )
        .expect("write session");
        let out = dir.path().join("exported.html");
        let parsed = parsed_with(Some(input.to_str().unwrap()), &[out.to_str().unwrap()]);
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        let code = run(&parsed, &agent_dir).expect("export runs");
        assert_eq!(code, 0);
        assert!(out.exists());
    }

    /// A missing input file surfaces the TS error (through the main entry's `Error: ...` prefix).
    #[test]
    fn missing_file_errors() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let parsed = parsed_with(Some("/nonexistent/session.jsonl"), &[]);
        let error = run(&parsed, &dir.path().join("agent")).expect_err("missing file must fail");
        assert!(error.starts_with("File not found:"), "unexpected: {error}");
    }

    #[test]
    fn exports_with_custom_theme_from_settings_themes_array_and_falls_back_when_missing() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let input = dir.path().join("s.jsonl");
        std::fs::write(
            &input,
            concat!(
                r##"{"type":"session","id":"s","version":3,"timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}"##,
                "\n",
                r##"{"type":"message","id":"e1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"hi"}}"##,
                "\n",
            ),
        )
        .expect("write session");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        std::fs::write(
            agent_dir.join("my-dark.json"),
            r##"{
                "name": "my-dark",
                "colors": { "accent": "#2468ac", "text": "" },
                "export": { "pageBg": "#010203" }
            }"##,
        )
        .expect("write theme");
        std::fs::write(
            agent_dir.join("settings.json"),
            r#"{"theme": "my-dark", "themes": ["my-dark.json"]}"#,
        )
        .expect("write settings");

        let out = dir.path().join("custom.html");
        let parsed = parsed_with(Some(input.to_str().unwrap()), &[out.to_str().unwrap()]);
        assert_eq!(
            run_in_cwd(&parsed, dir.path(), &agent_dir).expect("custom export runs"),
            0
        );
        let html = std::fs::read_to_string(&out).expect("read exported html");
        assert!(html.contains("--accent: #2468ac;"), "custom accent missing");
        assert!(
            html.contains("--exportPageBg: #010203;"),
            "custom pageBg missing"
        );

        std::fs::remove_file(agent_dir.join("my-dark.json")).expect("remove theme");
        let fallback_out = dir.path().join("fallback.html");
        let parsed_fb = parsed_with(
            Some(input.to_str().unwrap()),
            &[fallback_out.to_str().unwrap()],
        );
        assert_eq!(
            run_in_cwd(&parsed_fb, dir.path(), &agent_dir).expect("fallback export runs"),
            0
        );
        let fallback_html = std::fs::read_to_string(&fallback_out).expect("read fallback html");
        assert!(!fallback_html.contains("--accent: #2468ac;"));
        assert!(fallback_html.contains("--exportPageBg:"));
    }
}
