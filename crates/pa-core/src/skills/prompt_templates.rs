//! Prompt templates: slash-command expandable markdown templates.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::frontmatter::parse_frontmatter;
use super::{create_synthetic_source_info, skill_markdown_name, SourceInfo, SourceScope};
pub use pa_types::slash_commands::parse_slash_command;

/// A prompt template loaded from a markdown file.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PromptTemplate {
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
    pub content: String,
    pub source_info: SourceInfo,
    pub file_path: String,
}

/// Parse command arguments respecting quoted strings (bash-style).
#[must_use]
pub fn parse_command_args(args_string: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quote: Option<char> = None;
    // An explicitly quoted token is an argument even when empty.
    let mut quoted = false;
    for char in args_string.chars() {
        if let Some(quote) = in_quote {
            if char == quote {
                in_quote = None;
            } else {
                current.push(char);
            }
        } else if char == '"' || char == '\'' {
            in_quote = Some(char);
            quoted = true;
        } else if char.is_whitespace() {
            if !current.is_empty() || quoted {
                args.push(current.clone());
                current.clear();
                quoted = false;
            }
        } else {
            current.push(char);
        }
    }
    if !current.is_empty() || quoted {
        args.push(current);
    }
    args
}

/// Substitute `$1`, `$@`, `$ARGUMENTS`, and `${@:N:L}` placeholders.
/// No recursive substitution of argument values.
pub fn substitute_args(content: &str, args: &[String]) -> String {
    let all_args = args.join(" ");
    let mut out = String::with_capacity(content.len());
    let chars: Vec<char> = content.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let rest = &chars[i + 1..];
        // ${@:N[:L]} with digit-only N and L; anything else stays literal.
        if rest.first() == Some(&'{') {
            if let Some(close) = rest.iter().position(|c| *c == '}') {
                let inner: String = rest[1..close].iter().collect();
                if let Some((start, length)) = inner.strip_prefix("@:").and_then(parse_arg_slice) {
                    let slice: Vec<&str> = args
                        .iter()
                        .skip(start.saturating_sub(1))
                        .take(length.unwrap_or(usize::MAX))
                        .map(String::as_str)
                        .collect();
                    out.push_str(&slice.join(" "));
                    i += 1 + close + 1;
                    continue;
                }
            }
        }
        if rest.starts_with(&['A', 'R', 'G', 'U', 'M', 'E', 'N', 'T', 'S']) {
            out.push_str(&all_args);
            i += "$ARGUMENTS".len();
            continue;
        }
        if rest.first() == Some(&'@') {
            out.push_str(&all_args);
            i += 2;
            continue;
        }
        let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 {
            // `$0` and out-of-range positions expand to nothing (TS `args[n - 1] ?? ""`).
            let number: String = rest[..digits].iter().collect();
            if let Some(value) = number
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|index| args.get(index))
            {
                out.push_str(value);
            }
            i += 1 + digits;
            continue;
        }
        out.push('$');
        i += 1;
    }
    out
}

/// `N[:L]` of a `${@:N:L}` slice, digits only (TS `(\d+)(?::(\d+))?`).
fn parse_arg_slice(spec: &str) -> Option<(usize, Option<usize>)> {
    let number = |digits: &str| {
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse::<usize>().unwrap_or(usize::MAX))
    };
    match spec.split_once(':') {
        Some((start, length)) => Some((number(start)?, Some(number(length)?))),
        None => Some((number(spec)?, None)),
    }
}

fn load_template_from_file(file_path: &Path, source_info: SourceInfo) -> Option<PromptTemplate> {
    let raw_content = std::fs::read_to_string(file_path).ok()?;
    let (frontmatter, body) = parse_frontmatter(&raw_content);
    let frontmatter = frontmatter.unwrap_or_else(|_| serde_json::Map::new().into());
    let file_name = file_path.file_name()?.to_string_lossy();
    let name = file_name
        .strip_suffix(".md")
        .unwrap_or(&file_name)
        .to_string();

    let mut description = frontmatter
        .get("description")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    if description.is_empty() {
        if let Some(first_line) = body.lines().map(str::trim).find(|line| !line.is_empty()) {
            // JS slice(0, 60) counts UTF-16 code units; keep chars for parity
            // on the common ASCII case.
            let chars: Vec<char> = first_line.chars().collect();
            if chars.len() > 60 {
                description = chars[..60].iter().collect::<String>() + "...";
            } else {
                description = first_line.to_string();
            }
        }
    }
    let argument_hint = frontmatter
        .get("argument-hint")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    Some(PromptTemplate {
        name,
        description,
        argument_hint,
        content: body,
        source_info,
        file_path: file_path.display().to_string(),
    })
}

fn load_templates_from_dir(
    dir: &Path,
    get_source_info: &dyn Fn(&Path) -> SourceInfo,
) -> Vec<PromptTemplate> {
    let mut templates = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return templates;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !skill_markdown_name(&name) {
            continue;
        }
        if !std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        if let Some(template) = load_template_from_file(&path, get_source_info(&path)) {
            templates.push(template);
        }
    }
    templates
}

#[derive(Debug, Default)]
pub struct LoadPromptTemplatesOptions {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub prompt_paths: Vec<String>,
    pub include_defaults: bool,
}

fn normalize_path(input: &str) -> PathBuf {
    let trimmed = input.trim();
    let home = || pa_types::platform::home_dir().unwrap_or_default();
    if trimmed == "~" {
        return home();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home().join(rest);
    }
    if let Some(rest) = trimmed.strip_prefix('~') {
        return home().join(rest);
    }
    PathBuf::from(trimmed)
}

fn resolve_prompt_path(path: &str, cwd: &Path) -> PathBuf {
    let normalized = normalize_path(path);
    if normalized.is_absolute() {
        normalized
    } else {
        cwd.join(normalized)
    }
}

/// Load templates from agentDir/prompts/, `cwd/{CONFIG_DIR_NAME}/prompts/`, and
/// explicit paths (later entries win nothing: templates append in order).
#[must_use]
pub fn load_prompt_templates(options: &LoadPromptTemplatesOptions) -> Vec<PromptTemplate> {
    let mut templates = Vec::new();
    let global_prompts_dir = options.agent_dir.join("prompts");
    let project_prompts_dir = options
        .cwd
        .join(super::loader::CONFIG_DIR_NAME)
        .join("prompts");

    let is_under = |target: &Path, root: &Path| -> bool {
        std::fs::canonicalize(root).is_ok_and(|root| target == root || target.starts_with(root))
            || target == root
            || target.starts_with(root)
    };

    let get_source_info = |path: &Path| -> SourceInfo {
        if is_under(path, &global_prompts_dir) {
            return create_synthetic_source_info(
                &path.display().to_string(),
                "local",
                SourceScope::User,
                Some(&global_prompts_dir.display().to_string()),
            );
        }
        if is_under(path, &project_prompts_dir) {
            return create_synthetic_source_info(
                &path.display().to_string(),
                "local",
                SourceScope::Project,
                Some(&project_prompts_dir.display().to_string()),
            );
        }
        let base = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent().unwrap_or(path).to_path_buf()
        };
        create_synthetic_source_info(
            &path.display().to_string(),
            "local",
            SourceScope::Temporary,
            Some(&base.display().to_string()),
        )
    };

    if options.include_defaults {
        templates.extend(load_templates_from_dir(
            &global_prompts_dir,
            &get_source_info,
        ));
        templates.extend(load_templates_from_dir(
            &project_prompts_dir,
            &get_source_info,
        ));
    }
    for raw_path in &options.prompt_paths {
        let resolved = resolve_prompt_path(raw_path, &options.cwd);
        if !resolved.exists() {
            continue;
        }
        if resolved.is_dir() {
            templates.extend(load_templates_from_dir(&resolved, &get_source_info));
        } else if resolved.is_file() && resolved.to_string_lossy().ends_with(".md") {
            if let Some(template) = load_template_from_file(&resolved, get_source_info(&resolved)) {
                templates.push(template);
            }
        }
    }
    templates
}

/// Expand `/name args...` into the matching template, else return the text.
#[must_use]
pub fn expand_prompt_template(text: &str, templates: &[PromptTemplate]) -> String {
    let Some(parsed) = parse_slash_command(text) else {
        return text.to_string();
    };
    if let Some(template) = templates.iter().find(|t| t.name == parsed.0) {
        let args = parse_command_args(&parsed.1);
        return substitute_args(&template.content, &args);
    }
    text.to_string()
}

// `parseSlashCommand` (name, args for `/name args...`) is shared vocabulary:
// `pa_types::slash_commands::parse_slash_command`, re-exported above.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_args_quoting() {
        assert_eq!(
            parse_command_args("a \"b c\" 'd e' \"\""),
            vec!["a", "b c", "d e", ""]
        );
        assert_eq!(parse_command_args("  "), Vec::<String>::new());
    }

    #[test]
    fn substitutes_positional_and_slices() {
        let args = vec!["one".to_string(), "two".to_string(), "three".to_string()];
        assert_eq!(substitute_args("$1 and $2", &args), "one and two");
        assert_eq!(substitute_args("$@", &args), "one two three");
        assert_eq!(substitute_args("$ARGUMENTS", &args), "one two three");
        assert_eq!(substitute_args("${@:2}", &args), "two three");
        assert_eq!(substitute_args("${@:2:1}", &args), "two");
        assert_eq!(substitute_args("${@:9}", &args), "");
        assert_eq!(substitute_args("$5", &args), "");
        assert_eq!(substitute_args("plain text", &args), "plain text");
        // TS regex greedily matches $10 as positional 10 (missing -> empty).
        assert_eq!(substitute_args("cost is $10", &args), "cost is ");
        assert_eq!(substitute_args("[$0]", &args), "[]");
        assert_eq!(substitute_args("[$99999999999999999999999]", &args), "[]");
        assert_eq!(
            substitute_args("${@:abc} ${@:} ${@:2:x}", &args),
            "${@:abc} ${@:} ${@:2:x}"
        );
        assert_eq!(substitute_args("${@:0}", &args), "one two three");
        // Non-ASCII text before a placeholder.
        assert_eq!(
            substitute_args("Café $1 é$ARGUMENTS", &args),
            "Café one éone two three"
        );
    }

    #[test]
    fn slash_command_parsing() {
        assert_eq!(
            parse_slash_command("/review do it"),
            Some(("review".to_string(), "do it".to_string()))
        );
        assert_eq!(
            parse_slash_command("/review"),
            Some(("review".to_string(), String::new()))
        );
        assert_eq!(parse_slash_command("no slash"), None);
    }

    #[test]
    fn template_expansion() {
        let template = PromptTemplate {
            name: "fix".to_string(),
            description: "Fix issues".to_string(),
            argument_hint: Some("[issue]".to_string()),
            content: "Fix $1 and also $2 now".to_string(),
            source_info: create_synthetic_source_info("/p", "local", SourceScope::User, None),
            file_path: "/p/fix.md".to_string(),
        };
        assert_eq!(
            expand_prompt_template("/fix lint types", std::slice::from_ref(&template)),
            "Fix lint and also types now"
        );
        // Unknown commands pass through.
        assert_eq!(
            expand_prompt_template("/unknown x", std::slice::from_ref(&template)),
            "/unknown x"
        );
    }

    #[test]
    fn loads_templates_from_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let agent_dir = tmp.path().join("agent");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(agent_dir.join("prompts")).unwrap();
        std::fs::create_dir_all(project.join(".prime").join("agent").join("prompts")).unwrap();
        std::fs::write(
            agent_dir.join("prompts").join("global.md"),
            "Global prompt body",
        )
        .unwrap();
        std::fs::write(
            project
                .join(".prime")
                .join("agent")
                .join("prompts")
                .join("local.md"),
            "---\ndescription: A local one\n---\nBody here",
        )
        .unwrap();
        let templates = load_prompt_templates(&LoadPromptTemplatesOptions {
            cwd: project,
            agent_dir,
            prompt_paths: vec![],
            include_defaults: true,
        });
        let names: Vec<&str> = templates.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"global"));
        assert!(names.contains(&"local"));
        let local = templates.iter().find(|t| t.name == "local").unwrap();
        assert_eq!(local.description, "A local one");
        assert_eq!(local.content, "Body here");
        // Description falls back to the first body line, truncated at 60.
        let global = templates.iter().find(|t| t.name == "global").unwrap();
        assert_eq!(global.description, "Global prompt body");
    }
}
