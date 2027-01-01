// Pedantic-gate dispositions as src/lib.rs (large_futures/too_many_lines/casts).
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! Prompt guard tests: cache safety (static layers never contain dynamic content; the cached prefix
//! is byte-identical across sessions) and tool surface (the core layer's documented tools match the
//! real registered surface; a tool change without a prompt update fails here).

use std::collections::BTreeSet;
use std::path::Path;

use pa_core::prompts::layers::{CORE_LAYER, OPINIONATED_LAYER, USAGE_LAYER};
use pa_core::prompts::model_prompts::MODEL_PROMPTS_TOML;
use pa_core::prompts::system_prompt::{
    system_prompt_breakdown, BuildSystemPromptOptions, FactoryChild, SegmentKind,
};
use pa_core::resources::{ContextFile, LoadedResources};
use pa_core::settings::{Settings, SettingsManager};
use pa_core::skills::{load_skills_from_dir, Skill};

/// The workspace bundled skills directory (source-checkout layout):
/// pa-core lives at `<root>/crates/pa-core`.
fn bundled_skills_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("skills")
}

fn sorted_bundled_skills() -> Vec<Skill> {
    let skills_dir = bundled_skills_dir();
    let mut loaded = load_skills_from_dir(&skills_dir, "package");
    loaded
        .skills
        .sort_by(|left, right| left.name.cmp(&right.name));
    loaded.skills
}

fn default_settings() -> SettingsManager {
    SettingsManager::in_memory(&Settings::default())
}

/// A root daemon session's prompt inputs over borrowed settings,
/// resources, and skills.
fn session_options<'a>(
    settings: &'a SettingsManager,
    resources: &'a LoadedResources,
    skills: &'a [Skill],
) -> BuildSystemPromptOptions<'a> {
    BuildSystemPromptOptions {
        settings,
        resources,
        skills,
        selected_tools: vec!["python_repl"],
        model_prompt_extras: None,
        model_input: &[],
        cwd: "/w".to_string(),
        messages_path: Some("/log.jsonl".to_string()),
        generic_mcp_servers: Vec::new(),
        rlm_depth: 0,
        factory_child: None,
        refine_child: false,
        daemonless: false,
        cell_wait_budget: false,
        can_spawn: false,
        subagent_effort: None,
        terminal_supports_images: true,
    }
}

// Cache safety

/// Strings that only dynamic segments generate. If one of these ever appears in a static layer
/// file, the cached prefix has started leaking per-session content.
const DYNAMIC_ONLY_MARKERS: &[&str] = &[
    "Working directory:",
    "Conversation log:",
    "Recursive agent depth:",
    "Current date:",
    "<available_skills>",
    "Enabled generic MCP servers:",
    "# Project Context",
    "Pre-installed Python packages:",
    "You are a child agent spawned by",
];

#[test]
fn static_layers_contain_no_dynamic_content() {
    for (name, text) in [
        ("core", CORE_LAYER),
        ("usage", USAGE_LAYER),
        ("opinionated", OPINIONATED_LAYER),
        ("model-prompts", MODEL_PROMPTS_TOML),
    ] {
        for marker in DYNAMIC_ONLY_MARKERS {
            assert!(
                !text.contains(marker),
                "static layer {name} contains dynamic-only marker {marker:?}: \
                 dynamic content must stay in the tail, not the cacheable prefix"
            );
        }
    }
}

#[test]
fn cached_prefix_is_stable_across_sessions() {
    let skills = sorted_bundled_skills();
    let settings = default_settings();
    let resources = LoadedResources::default();
    let mut options = session_options(&settings, &resources, &skills);
    options.cwd = "/first/cwd".to_string();
    options.messages_path = Some("/first/session.jsonl".to_string());
    options.model_prompt_extras = Some("model guidance.");
    let first = system_prompt_breakdown(&options);

    let other_settings = SettingsManager::in_memory(
        &serde_json::from_value(serde_json::json!({ "agentInbox": { "enabled": false } })).unwrap(),
    );
    let other_resources = LoadedResources {
        agents_files: vec![ContextFile {
            path: "AGENTS.md".into(),
            content: "Never commit main.".into(),
        }],
        append_system_prompt: vec!["And one more thing.".into()],
        ..Default::default()
    };
    let mut options = session_options(&other_settings, &other_resources, &skills);
    options.cwd = "/completely/different".into();
    options.messages_path = None;
    options.model_prompt_extras = Some("model guidance.");
    options.rlm_depth = 3;
    options.generic_mcp_servers = vec!["slack".into(), "github".into()];
    let second = system_prompt_breakdown(&options);

    assert_eq!(first.cached_prefix_len, second.cached_prefix_len);
    assert_eq!(
        &first.assembled[..first.cached_prefix_len],
        &second.assembled[..second.cached_prefix_len]
    );
    assert_eq!(
        &first.assembled[..first.cached_prefix_len],
        &format!(
            "{}\n\n{}\n\n{}\n\nmodel guidance.",
            CORE_LAYER.trim(),
            USAGE_LAYER.trim(),
            OPINIONATED_LAYER.trim()
        )
    );

    let first_tail = &first.assembled[first.cached_prefix_len..];
    assert!(first_tail.contains("Current date: "));
    assert!(first_tail.contains("Working directory: /first/cwd"));
    assert!(first_tail.contains("Recursive agent depth: 0 (root)"));
    assert!(first_tail.contains("<available_skills>"));
    assert!(first_tail.contains("Pre-installed Python packages:"));
    let second_tail = &second.assembled[second.cached_prefix_len..];
    assert!(second_tail.contains("/completely/different"));
    assert!(second_tail.contains("Enabled generic MCP servers: `github`, `slack`."));
    assert!(second_tail.contains("Recursive agent depth: 3 (not root)"));
    assert!(second_tail.contains("You are a child agent spawned by your parent agent."));
    assert!(second_tail.contains("# Project Context"));
    assert!(second_tail.ends_with("And one more thing."));

    for segment in &first.segments {
        let inside = first
            .assembled
            .find(&segment.text)
            .is_some_and(|at| at < first.cached_prefix_len);
        assert_eq!(
            inside,
            segment.kind == SegmentKind::Static,
            "segment {} on the wrong side of the cache boundary",
            segment.name
        );
    }
}

// Tool surface

/// Host-request types that are host-internal plumbing, not model-facing
/// programmatic tools (the prompt must not document them).
const INTERNAL_HOST_REQUESTS: &[&str] = &[
    "model.info",
    "mcp.config",
    "mcp.refresh",
    "mcp.begin_login",
    // The runtime's detached-bash notice pair (the kernel's bash module
    // fires them; the model never calls them).
    "bash.completed",
    "bash.consumed",
    // The factory module reports run milestones; the model never calls it.
    "factory.progress",
    // The bash module queries the host's live active subagent count for
    // dynamic await window scaling; the model never calls it.
    "rlm.active_subagent_count",
];

/// Map one registered host-request type to the prompt token that documents
/// it. `None` when the request is host-internal.
fn prompt_token_for_host_request(request: &str) -> Option<String> {
    if INTERNAL_HOST_REQUESTS.contains(&request) {
        return None;
    }
    Some(
        match request {
            "rlm.run" => "rlm.spawn",
            "rlm.progress.note" => "rlm.progress_note",
            "agent_observe.list" | "agent_message.list_agents" => "agent_observe.list_agents",
            "agent_observe.get" => "agent_observe.get_agent",
            "agent_observe.recent" => "agent_observe.recent_messages",
            "agent_observe.session_messages" => "rlm.session.messages",
            "rlm.board.post" | "rlm.board.read" | "rlm.board.claim" | "rlm.board.release"
            | "rlm.board.vote" | "rlm.board.tally" => "rlm.board",
            other => other,
        }
        .to_string(),
    )
}

/// Kernel-side programmatic tools implemented by the vendored `prime-agent-runtime` package
/// (generic MCP calls). Update together with the runtime sidecar.
const KERNEL_LOCAL_TOKENS: &[&str] = &[
    "mcp.list_tools",
    "mcp.call_tool",
    "mcp.search_tools",
    "mcp.describe_tool",
];

/// The vendored runtime's harness-state API (`rlm.harness` CRUD and
/// `rlm.get_harness_state`) plus its sanctioned terminal turn call
/// (`rlm.end_turn`). Update together with the runtime sidecar.
const HARNESS_TOKENS: &[&str] = &[
    "rlm.end_turn",
    "rlm.harness.create_memory",
    "rlm.harness.update_memory",
    "rlm.harness.delete_memory",
    "rlm.harness.create_prompt_note",
    "rlm.harness.update_prompt_note",
    "rlm.harness.delete_prompt_note",
    "rlm.harness.create_skill",
    "rlm.harness.update_skill",
    "rlm.harness.delete_skill",
    "rlm.harness.create_subagent",
    "rlm.harness.update_subagent",
    "rlm.harness.delete_subagent",
    "rlm.harness.record_refinement",
    "rlm.harness.plan_refinement",
    "rlm.harness.overview",
    "rlm.harness.search",
    "rlm.get_harness_state",
];

/// A host-request type literal: lowercase dotted name (`rlm.collect`).
fn is_request_type_literal(literal: &str) -> bool {
    !literal.is_empty()
        && literal
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
        && literal
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.')
        && literal.contains('.')
}

/// Scan the pa-core sources for every host-request type the session engine
/// registers: `handlers.register("<type>", ...)` literals plus
/// `for request_type in [ "<type>", ... ]` loop tables.
fn registered_host_requests() -> BTreeSet<String> {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeSet::new();
    let mut stack = vec![src_root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("read source");
            // Direct registrations: the request type is the FIRST
            // argument of each `.register(` — a literal right at the
            // call's head counts; anything after a non-literal first
            // argument is not the request type.
            for remainder in source.split(".register(").skip(1) {
                let rest = remainder.trim_start();
                if rest.starts_with('"') {
                    if let Some(literal) = first_string_literal(rest) {
                        if is_request_type_literal(&literal) {
                            found.insert(literal);
                        }
                    }
                }
            }
            // Loop tables: `for request_type in [ "a.b", ... ]`.
            for remainder in source.split("for request_type in").skip(1) {
                let Some(open) = remainder.find('[') else {
                    continue;
                };
                let Some(close) = remainder[open..].find(']') else {
                    continue;
                };
                for literal in all_string_literals(&remainder[open..open + close]) {
                    if is_request_type_literal(&literal) {
                        found.insert(literal);
                    }
                }
            }
        }
    }
    found
}

fn first_string_literal(text: &str) -> Option<String> {
    let open = text.find('"')?;
    let tail = &text[open + 1..];
    let close = tail.find('"')?;
    Some(tail[..close].to_string())
}

fn all_string_literals(text: &str) -> Vec<String> {
    let mut literals = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('"') {
        let tail = &rest[open + 1..];
        match tail.find('"') {
            Some(close) => {
                literals.push(tail[..close].to_string());
                rest = &tail[close + 1..];
            }
            None => break,
        }
    }
    literals
}

/// Kernel-bound REPL names from the real bootstrap code (`rlm`, `bash`,
/// `mcp`), derived from `build_rlm_bootstrap_code`.
fn kernel_bound_names() -> BTreeSet<String> {
    let code = pa_core::kernel::bootstrap::build_rlm_bootstrap_code(&[], false);
    let mut names = BTreeSet::new();
    for line in code.lines() {
        let line = line.trim_start();
        if line.starts_with("rlm = ") {
            names.insert("rlm".to_string());
        }
        if line.starts_with("bash = ") {
            names.insert("bash".to_string());
        }
        if let Some(rest) = line.strip_prefix("import rlm.mcp as ") {
            names.insert(rest.trim().to_string());
        }
    }
    names
}

/// One bundled Python skill's public module-level functions (column-zero
/// `def`/`async def` only, so nested helpers stay out).
fn python_skill_functions(package_path: &Path) -> Vec<String> {
    let mut functions = Vec::new();
    let mut stack = vec![package_path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("py") {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in source.lines() {
                let after = line
                    .strip_prefix("async def ")
                    .or_else(|| line.strip_prefix("def "));
                if let Some(signature) = after {
                    if let Some(name) = signature.split(['(', ':']).next() {
                        functions.push(name.trim().to_string());
                    }
                }
            }
        }
    }
    functions
}

/// Bundled skills that are auth-gated builtin MCP integrations: they are disabled in sessions whose
/// user is not logged into the integration, so the prompt documents them only through the dynamic
/// skills inventory (and its generic "additional skills may exist" note), not as API surface.
fn auth_gated_bundled_skills() -> BTreeSet<String> {
    pa_core::mcp::BUILTIN_MCP_CATALOG
        .iter()
        .map(|(server, _, _)| server.to_string())
        .collect()
}

/// Conditionally-available bundled skills: the websearch skill rides with its
/// credential (an unset `bundledSkills.websearch` resolves with the selected
/// provider's stored or ambient key), so keyless installs exclude it — it must never be
/// documented as static core-tool surface; the dynamic skills inventory
/// renders it only on installs where it resolves enabled.
fn settings_gated_bundled_skills() -> BTreeSet<String> {
    ["websearch".to_string()].into_iter().collect()
}

/// (import name, public functions) for every bundled Python skill that is
/// always available (auth-gated integrations and the conditionally-available
/// websearch skill excluded).
fn bundled_python_skills() -> Vec<(String, Vec<String>)> {
    let gated = auth_gated_bundled_skills();
    let settings_gated = settings_gated_bundled_skills();
    sorted_bundled_skills()
        .into_iter()
        .filter(|skill| {
            skill
                .python
                .as_ref()
                .is_none_or(|python| !gated.contains(&python.import_name))
        })
        .filter(|skill| !settings_gated.contains(&skill.name))
        .filter_map(|skill| {
            let python = skill.python?;
            let mut functions = python_skill_functions(&python.package_path)
                .into_iter()
                .filter(|name| !name.starts_with('_'))
                .collect::<Vec<_>>();
            functions.sort();
            Some((python.import_name, functions))
        })
        .collect()
}

/// The surface tokens the prompt is allowed to document: kernel-bound names, registered host
/// requests, bundled Python skills, and the runtime-package (harness + generic MCP) API.
fn allowed_surface_tokens() -> BTreeSet<String> {
    let mut allowed = BTreeSet::new();
    allowed.extend(kernel_bound_names());
    for request in registered_host_requests() {
        if let Some(token) = prompt_token_for_host_request(&request) {
            allowed.insert(token);
        }
    }
    for (import, functions) in bundled_python_skills() {
        allowed.insert(import.clone());
        for function in functions {
            allowed.insert(format!("{import}.{function}"));
        }
    }
    for token in KERNEL_LOCAL_TOKENS.iter().chain(HARNESS_TOKENS) {
        allowed.insert(token.to_string());
    }
    allowed
}

/// The surface tokens the prompt MUST document. Stricter than the allowed set: skill entry points
/// (`run`/`status`) are callable through the module itself, so the module bullet suffices for them.
fn required_surface_tokens() -> BTreeSet<String> {
    let mut required = BTreeSet::new();
    for request in registered_host_requests() {
        if let Some(token) = prompt_token_for_host_request(&request) {
            required.insert(token);
        }
    }
    for (import, functions) in bundled_python_skills() {
        required.insert(import.clone());
        for function in functions {
            if function == "run" || function == "status" {
                continue;
            }
            required.insert(format!("{import}.{function}"));
        }
    }
    for token in KERNEL_LOCAL_TOKENS.iter().chain(HARNESS_TOKENS) {
        required.insert(token.to_string());
    }
    required
}

/// Surface tokens documented in the core layer and in a factory emit
/// child's dynamic tail (the only prompt that needs `factory.emit` and
/// `factory.inputs`): bullet entries whose first backtick token is a
/// lowercase module path.
fn documented_surface_tokens() -> BTreeSet<String> {
    let settings = default_settings();
    let resources = LoadedResources::default();
    let mut emit_child = session_options(&settings, &resources, &[]);
    emit_child.rlm_depth = 1;
    emit_child.factory_child = Some(FactoryChild::Emit);
    let breakdown = system_prompt_breakdown(&emit_child);
    let dynamic_tail = &breakdown.assembled[breakdown.cached_prefix_len..];
    let mut documented = BTreeSet::new();
    for line in CORE_LAYER.lines().chain(dynamic_tail.lines()) {
        let Some(rest) = line.trim_start().strip_prefix("- `") else {
            continue;
        };
        let Some(end) = rest.find('`') else {
            continue;
        };
        let token = rest[..end].split('(').next().unwrap_or_default().trim();
        let valid = token
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
            && token
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.')
            && !token.is_empty();
        if valid {
            documented.insert(token.to_string());
        }
    }
    documented
}

#[test]
fn core_layer_documents_the_real_tool_surface() {
    let documented = documented_surface_tokens();
    let allowed = allowed_surface_tokens();
    let required = required_surface_tokens();

    assert!(
        !required.is_empty() && !documented.is_empty(),
        "surface extraction produced nothing; the guard would be vacuous"
    );

    for token in &documented {
        let root = token.split('.').next().expect("non-empty token");
        let known = allowed.contains(token)
            || allowed.contains(root)
            || allowed
                .iter()
                .any(|candidate| candidate.starts_with(&format!("{root}.")));
        assert!(
            known,
            "prompt documents unknown tool {token:?}: a tool-surface change must \
             update prompts/layers/core.md (and this test's token mapping)"
        );
    }

    for token in &required {
        let documented_form = documented.contains(token)
            || documented
                .iter()
                .any(|entry| entry.starts_with(&format!("{token}.")))
            || documented
                .iter()
                .any(|entry| entry.starts_with(token.as_str()) && entry.contains('.'));
        assert!(
            documented_form,
            "tool {token:?} is on the registered surface but the prompt does not \
             document it: update prompts/layers/core.md"
        );
    }
}

// Packaged-set discovery

/// Every shipped skill directory is discoverable: the bundled `skills/` tree
/// loads name-for-name through the real discovery path, so a broken SKILL.md
/// (frontmatter that fails to parse, an empty description) fails here instead
/// of silently vanishing from the prompt and `/skill:<name>` lookup.
#[test]
fn every_shipped_skill_is_discoverable() {
    let skills_dir = bundled_skills_dir();
    let mut shipped: Vec<String> = std::fs::read_dir(&skills_dir)
        .expect("bundled skills directory")
        .filter_map(|entry| {
            let entry = entry.expect("skill dir entry");
            (entry.path().join("SKILL.md").is_file())
                .then(|| entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    shipped.sort_unstable();
    assert!(
        !shipped.is_empty(),
        "the bundled skills directory must ship skills"
    );

    let skills = sorted_bundled_skills();
    let loaded: Vec<String> = skills.iter().map(|skill| skill.name.clone()).collect();
    assert_eq!(
        loaded, shipped,
        "every shipped skill directory must be discoverable"
    );
    for skill in &skills {
        assert_eq!(
            skill.file_path,
            skills_dir.join(&skill.name).join("SKILL.md"),
            "skill {} must load from its shipped directory",
            skill.name
        );
    }

    let mcp_skill = skills
        .iter()
        .find(|skill| skill.name == "mcp")
        .expect("the generic mcp skill is packaged");
    assert!(
        mcp_skill.python.is_none(),
        "the mcp skill is documentation for the pre-imported runtime module, not a Python package"
    );
}

/// The bounded-await contract renders wherever the Python REPL does: every session kind, daemon
/// or daemonless, registers the bash completion notice the degrade relies on.
#[test]
fn bounded_await_contract_renders_in_daemon_and_daemonless_sessions() {
    let skills = sorted_bundled_skills();
    let settings = default_settings();
    let resources = LoadedResources::default();
    let mut options = session_options(&settings, &resources, &skills);
    for daemonless in [false, true] {
        options.daemonless = daemonless;
        let prompt = system_prompt_breakdown(&options).assembled;
        assert!(
            prompt.contains("`r.running` is True")
                && prompt.contains("`r.exit_code` is None"),
            "daemonless={daemonless}: the prompt must carry the bounded-await result contract: {prompt}"
        );
    }
}

/// The generic mcp skill loads through the normal markdown discovery and renders in the
/// `<available_skills>` inventory exactly like any other markdown skill: the `[skill name
/// location]`-style XML the TS `formatSkillsForPrompt` emits, without a `python_import` line.
#[test]
fn generic_mcp_skill_renders_in_the_prompt_inventory() {
    let skills = sorted_bundled_skills();
    let settings = default_settings();
    let resources = LoadedResources::default();
    let mut options = session_options(&settings, &resources, &skills);
    let breakdown = system_prompt_breakdown(&options);
    let inventory = breakdown
        .segments
        .iter()
        .find(|segment| {
            matches!(segment.kind, SegmentKind::Dynamic)
                && segment.text.contains("<available_skills>")
        })
        .map(|segment| segment.text.clone())
        .expect("the skills inventory segment renders");
    assert!(inventory.contains("<name>mcp</name>"));
    assert!(inventory.contains("<type>markdown</type>"));
    let mcp_block_start = inventory
        .find("<name>mcp</name>")
        .expect("the mcp skill block");
    let mcp_block_end = inventory[mcp_block_start..]
        .find("</skill>")
        .map_or(inventory.len(), |end| mcp_block_start + end);
    let mcp_block = &inventory[mcp_block_start..mcp_block_end];
    assert!(
        !mcp_block.contains("python_import"),
        "a markdown skill never carries a python_import line"
    );
    options.generic_mcp_servers = vec!["notion".into()];
    let second = system_prompt_breakdown(&options);
    assert!(second
        .assembled
        .contains("await mcp.list_tools(\"notion\")"));
}

// Async turn discipline

/// Wordings that would ban sleeping or sleep polling outright; no prompt layer may carry them.
const SLEEP_BAN_PHRASES: [&str; 6] = [
    "Never call `asyncio.sleep",
    "Never call `time.sleep",
    "never call `time.sleep",
    "Do not use `time.sleep",
    "do not use sleep loops",
    "do not sleep, poll",
];

/// Since #3580 every session kind wakes on bash completion: daemonless runs
/// get a queued `[bash-done]` turn, so the static usage layer must not carry
/// the pre-#3580 rule to await commands before ending the turn.
#[test]
fn usage_layer_has_no_await_before_turn_end_rule() {
    assert!(
        !USAGE_LAYER.contains("await commands before ending the turn"),
        "every session kind has completion notifications: the await-before-turn-end rule is stale"
    );
    let neon_async_layer: &str = include_str!("../src/prompts/layers/neon-async-v2.md");
    assert!(
        USAGE_LAYER.contains(
            "Long-running cells, awaiting a handle, and waits (such as `await asyncio.sleep(...)` or `time.sleep(...)`) keep the turn open."
        ),
        "the usage layer must keep waits allowed consistently"
    );
    assert!(
        USAGE_LAYER.contains(
            "Prefer awaiting a handle or waiting for the completion notice for background jobs and subagents, and prefer `await asyncio.sleep(...)` over blocking `time.sleep(...)`"
        ),
        "the usage layer must express preference without banning sleep or sleep polling"
    );
    assert!(
        neon_async_layer.contains(
            "Prefer awaiting handles or waiting for completion notices for background work"
        ),
        "neon-async-v2 must align on preference without banning sleep or sleep polling"
    );
    let tool = pa_core::create_ipython_tool_definition(
        "",
        pa_core::IpythonToolOptions {
            provisioner: std::sync::Arc::new(
                pa_core::kernel::provisioner::IpythonKernelProvisioner::new(
                    std::env::temp_dir(),
                    pa_core::kernel::provisioner::IpythonKernelProvisionerOptions::default(),
                ),
            ),
            on_late_sent_agent_message: None,
            spin_detector: None,
        },
    );
    let tool_desc = tool.description.as_str();
    assert!(
        tool_desc.contains(
            "Long-running cells, awaiting a handle, and waits (`await asyncio.sleep(...)` or `time.sleep(...)`) keep the turn open; prefer `await asyncio.sleep(...)` over blocking `time.sleep(...)` and prefer awaiting handles or completion notices for background work."
        ),
        "ipython_tool_description must match the consistent sleep/wait guidance"
    );
    for (name, text) in [
        ("usage.md", USAGE_LAYER),
        ("neon-async-v2.md", neon_async_layer),
        ("ipython_tool_description", tool_desc),
    ] {
        for forbidden in SLEEP_BAN_PHRASES {
            assert!(
                !text.contains(forbidden),
                "{name} must not ban sleeping or sleep polling (found {forbidden:?})"
            );
        }
    }
    let skills = sorted_bundled_skills();
    let resources = LoadedResources::default();
    let inbox_on = default_settings();
    let inbox_off_settings: pa_core::settings::Settings =
        serde_json::from_value(serde_json::json!({ "agentInbox": { "enabled": false } }))
            .expect("agentInbox settings");
    let inbox_off = SettingsManager::in_memory(&inbox_off_settings);
    for (label, settings, daemonless) in [
        ("daemonless", &inbox_on, true),
        ("daemon-inbox-on", &inbox_on, false),
        ("daemon-inbox-off", &inbox_off, false),
    ] {
        let mut options = session_options(settings, &resources, &skills);
        options.daemonless = daemonless;
        options.cell_wait_budget = true;
        let prompt = system_prompt_breakdown(&options).assembled;
        assert!(
            prompt.contains(
                "Long-running cells, awaiting a handle, and waits (`await asyncio.sleep(...)` or `time.sleep(...)`) keep the turn open. Prefer awaiting a handle or waiting for completion notices for background work, and prefer `await asyncio.sleep(...)` over blocking `time.sleep(...)`, because blocking code holds the kernel once the cell is backgrounded, so no other cell can run."
            ),
            "{label}: session role must match the consistent sleep/wait guidance"
        );
        for forbidden in SLEEP_BAN_PHRASES {
            assert!(
                !prompt.contains(forbidden),
                "{label}: assembled prompt must not ban sleeping or sleep polling (found {forbidden:?})"
            );
        }
    }
}

#[test]
fn system_prompt_aligns_dynamic_bash_wait_and_avoids_hallucination_bracket_tags() {
    let skills = sorted_bundled_skills();
    let settings = default_settings();
    let resources = LoadedResources::default();
    let options = session_options(&settings, &resources, &skills);
    let prompt = pa_core::prompts::build_system_prompt(&options);
    assert!(
        prompt.contains(
            "tightening the wait window when multiple background jobs or subagents are active"
        ),
        "system prompt must describe the dynamic bash wait window without hardcoding band numbers"
    );
    let override_settings = pa_core::settings::Settings {
        bash_await_timeout_ms: Some(5_000),
        ..Default::default()
    };
    let override_manager = pa_core::settings::SettingsManager::in_memory(&override_settings);
    let override_options = session_options(&override_manager, &resources, &skills);
    let override_prompt = pa_core::prompts::build_system_prompt(&override_options);
    assert!(
        override_prompt
            .contains("`await bash(cmd)` waits up to 5 seconds for the command to finish."),
        "system prompt must state the configured bashAwaitTimeoutMs override: {override_prompt}"
    );
    assert!(
        !prompt.contains("waits at most 1 second"),
        "stale 1-second bash wait wording must be removed"
    );
    assert!(
        !prompt.contains("[bash-done]"),
        "bracket-tag [bash-done] wording invites model self-continuation"
    );
    assert!(
        !prompt.contains("[cell-done]"),
        "bracket-tag [cell-done] wording invites model self-continuation"
    );
    assert!(
        !prompt.contains("[<kind>"),
        "fake-user bracket header template must be removed from core layer"
    );
    assert!(
        prompt.contains("<harness_notice"),
        "core layer must describe closed <harness_notice> tags"
    );
}
