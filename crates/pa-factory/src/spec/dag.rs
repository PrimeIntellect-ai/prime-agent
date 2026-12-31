use serde_json::{Map, Value};

use super::py_str;
use super::validate::{
    check_run_fields, check_state_fields, is_resident, nonempty_str, port_list, states_by_id,
};

fn input_sources(node: &Map<String, Value>) -> Vec<String> {
    port_list(node, "inputs")
        .iter()
        .filter_map(|input| input.get("from").and_then(Value::as_str))
        .filter_map(|source| source.split_once('.').map(|(state, _)| state.to_string()))
        .collect()
}

/// Dependency edges of one dag node: `depends_on`, then input sources,
/// each once.
fn dag_edges(node: &Map<String, Value>) -> Vec<String> {
    let mut edges: Vec<String> = Vec::new();
    for dep in port_list(node, "depends_on") {
        if let Some(dep) = nonempty_str(Some(dep)) {
            if !edges.iter().any(|edge| edge == dep) {
                edges.push(dep.to_string());
            }
        }
    }
    for source in input_sources(node) {
        if !edges.contains(&source) {
            edges.push(source);
        }
    }
    edges
}

/// Check a dag-form spec and compile it to machine form.
pub(super) fn compile_dag(dag: &Map<String, Value>) -> Result<Value, Vec<String>> {
    let mut errors = Vec::new();
    let mut run = None;
    match dag.get("run") {
        None | Some(Value::Null) => {}
        Some(Value::Object(object)) => run = Some(object),
        Some(_) => errors.push("run must be an object".to_string()),
    }
    let run_budget = check_run_fields(run, &mut errors);
    let Some(nodes) = dag.get("nodes").and_then(Value::as_array) else {
        errors.push("factory dag requires a nodes list".to_string());
        return Err(errors);
    };
    if nodes.is_empty() {
        errors.push("factory dag must declare at least one node".to_string());
        return Err(errors);
    }
    let by_id = states_by_id(nodes, "nodes", "node", &mut errors);
    for (node_id, node) in &by_id {
        check_state_fields(node, run_budget, &by_id, "node", &mut errors);
        if input_sources(node).iter().any(|source| source == node_id) {
            errors.push(format!("node {node_id} cannot depend on itself"));
        }
        match node.get("depends_on") {
            None | Some(Value::Null) => {}
            Some(Value::Array(deps)) => {
                for dep in deps {
                    match nonempty_str(Some(dep)) {
                        None => errors.push(format!(
                            "node {node_id} depends_on entries must be non-empty node id strings"
                        )),
                        Some(dep) if dep == node_id => {
                            errors.push(format!("node {node_id} cannot depend on itself"));
                        }
                        Some(dep) => match by_id.iter().find(|(id, _)| id == dep) {
                            None => errors.push(format!(
                                "node {node_id} depends on unknown node {}",
                                py_str(dep)
                            )),
                            Some((_, target)) if is_resident(target) => errors.push(format!(
                                "node {node_id} cannot depend on resident node {}",
                                py_str(dep)
                            )),
                            Some(_) => {}
                        },
                    }
                }
            }
            Some(_) => errors.push(format!(
                "node {node_id} depends_on must be a list of node ids"
            )),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut states = Vec::new();
    let mut transitions = Vec::new();
    for node in nodes {
        let node = node.as_object().expect("checked above");
        let edges = dag_edges(node);
        let mut state = Map::new();
        state.insert("id".to_string(), node["id"].clone());
        state.insert("entry".to_string(), Value::Bool(edges.is_empty()));
        state.insert("max_entries".to_string(), Value::from(1));
        for key in [
            "subagent",
            "python",
            "lifecycle",
            "budget_ms",
            "retries",
            "failure_policy",
            "inputs",
            "outputs",
            "foreach",
        ] {
            if let Some(value) = node.get(key) {
                state.insert(key.to_string(), value.clone());
            }
        }
        states.push(Value::Object(state));
        if !edges.is_empty() {
            let from = if edges.len() == 1 {
                Value::from(edges[0].clone())
            } else {
                Value::from(edges)
            };
            transitions.push(serde_json::json!({"from": from, "to": node["id"].clone()}));
        }
    }
    let mut machine = Map::new();
    if let Some(run) = run {
        machine.insert("run".to_string(), Value::Object(run.clone()));
    }
    machine.insert("states".to_string(), Value::Array(states));
    machine.insert("transitions".to_string(), Value::Array(transitions));
    Ok(Value::Object(machine))
}
