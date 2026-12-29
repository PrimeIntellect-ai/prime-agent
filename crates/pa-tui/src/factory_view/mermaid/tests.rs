//! Internal mermaid-module tests: the file-segment split, the label
//! entity decoder, and the chat family parsers.

use super::label::decode_label;
use super::{parse_mermaid, split_mermaid_fences, FileSegment, Mermaid};

#[test]
fn mermaid_examples_inside_markdown_fences_remain_text() {
    let example = "~~~markdown\n```mermaid\nflowchart TB\nA --> B\n```\n~~~\n\n";
    let text = format!("{example}```mermaid\nflowchart TB\nC --> D\n```\n");
    let segments = split_mermaid_fences(&text);
    assert!(
        matches!(&segments[..], [FileSegment::Text(prose), FileSegment::Mermaid(graph)] if prose == example && graph == "flowchart TB\nC --> D\n"),
        "{} segments",
        segments.len()
    );
    let segments = split_mermaid_fences("~~~mermaid\nflowchart TB\nA --> B\n~~~\n");
    assert!(
        matches!(&segments[..], [FileSegment::Mermaid(graph)] if graph == "flowchart TB\nA --> B\n")
    );
}

#[test]
fn label_entities_decode_to_their_text() {
    let Mermaid::Diagram { states, transitions } = parse_mermaid(
        "stateDiagram-v2\nstate \"Review#59; done\" as a\na --> b: verdict.approved eq #34;yes#34;\nb --> a: note#10;here\nc --> d: #x22;quoted#x22;\n",
    )
    .unwrap()
    else {
        panic!("expected diagram")
    };
    assert_eq!(states[0].id, "Review; done");
    assert_eq!(
        transitions[0].when.as_deref(),
        Some("verdict.approved eq \"yes\"")
    );
    assert_eq!(transitions[1].when.as_deref(), Some("note here"));
    assert_eq!(transitions[2].when.as_deref(), Some("\"quoted\""));
}

#[test]
fn an_ordinary_hash_never_eats_a_later_entity() {
    let Mermaid::Diagram { transitions, .. } =
        parse_mermaid("stateDiagram-v2\na --> b: Issue #123: #quot;yes#quot;\n").unwrap()
    else {
        panic!("expected diagram")
    };
    assert_eq!(transitions[0].when.as_deref(), Some("Issue #123: \"yes\""));
}

#[test]
fn generated_foreach_labels_drop_the_break_tag() {
    let Mermaid::Diagram { states, .. } =
        parse_mermaid("flowchart TB\nplan[\"plan<br/>foreach: over items (max 2)\"]\n").unwrap()
    else {
        panic!("expected graph")
    };
    assert_eq!(
        states[0].label.as_deref(),
        Some("plan foreach: over items (max 2)")
    );
}

#[test]
fn many_hashes_before_a_semicolon_decode_in_linear_time() {
    let label = format!("{}{}", "#".repeat(200_000), ";#34;");
    let started = std::time::Instant::now();
    let decoded = decode_label(&label);
    assert_eq!(&decoded[decoded.len() - 2..], ";\"");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "decode took {:?}",
        started.elapsed()
    );
}

#[test]
fn sequence_diagram_parses_frames_and_participants() {
    let text = "sequenceDiagram\nactor Client\nparticipant S as Server\nparticipant DB\nautonumber\nClient ->> S: POST\nS -->> Client: 200\nloop Retry\nS ->> DB: query\nalt found\nDB -->> S: row\nelse missing\nDB -->> S: 404\nend\nend\n";
    let Mermaid::Sequence(_) = parse_mermaid(text).unwrap() else {
        panic!("expected sequence diagram");
    };
}

#[test]
fn class_diagram_parses_blocks_and_relations() {
    let text = "classDiagram\nclass Animal {\n  +String name\n  +eat() void\n}\nclass Cat\nAnimal <|-- Cat : extends\nAnimal \"1\" o-- \"*\" Owner\n";
    let Mermaid::Class(_) = parse_mermaid(text).unwrap() else {
        panic!("expected class diagram");
    };
}

#[test]
fn er_diagram_parses_entities_and_relationships() {
    let text =
        "erDiagram\nCUSTOMER ||--o{ ORDER : places\nCUSTOMER {\n  string id PK\n  string name\n}\n";
    let Mermaid::Er(_) = parse_mermaid(text).unwrap() else {
        panic!("expected er diagram");
    };
}

#[test]
fn mindmap_parses_indented_tree() {
    let text = "mindmap\n  root((AI))\n    Models\n      LLM\n    Data\n";
    let Mermaid::Mindmap(_) = parse_mermaid(text).unwrap() else {
        panic!("expected mindmap");
    };
}

#[test]
fn pie_parses_title_and_slices() {
    let text = "pie\ntitle Share\n\"A\" : 40\n\"B\" : 60\n";
    let Mermaid::Pie(_) = parse_mermaid(text).unwrap() else {
        panic!("expected pie");
    };
}

#[test]
fn timeline_parses_sections_and_events() {
    let text = "timeline\ntitle History\nsection Early\n2016 : founded\n2019 : Series A\n";
    let Mermaid::Timeline(_) = parse_mermaid(text).unwrap() else {
        panic!("expected timeline");
    };
}

#[test]
fn gitgraph_parses_commits_branches_and_merges() {
    let text = "gitGraph\ncommit id: \"a\"\nbranch feat\ncheckout feat\ncommit\ncheckout main\nmerge feat\n";
    let Mermaid::GitGraph(_) = parse_mermaid(text).unwrap() else {
        panic!("expected git graph");
    };
}

#[test]
fn a_still_unsupported_family_answers_unsupported() {
    let Mermaid::Unsupported(kind) = parse_mermaid("quadrantChart\ntitle T\n").unwrap() else {
        panic!("expected unsupported");
    };
    assert_eq!(kind, "quadrantChart");
}
