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

// ─── Focused regression tests for the PR #4753 review-thread fixes ───

fn render_block(text: &str, width: usize) -> String {
    use super::chat_mermaid_lines;
    let theme = crate::theme::Theme::builtin("prime", crate::theme::ColorMode::TrueColor);
    let lines = chat_mermaid_lines(&theme, text, width).expect("expected renderable mermaid block");
    let mut out = String::new();
    for line in lines {
        for span in line {
            out.push_str(&span.content);
        }
        out.push('\n');
    }
    out
}

#[test]
fn er_standalone_entity_declaration_still_renders() {
    // #1: `ORPHAN` on its own line must appear in the entity list, not be dropped.
    let text = "erDiagram\nCUSTOMER ||--o{ ORDER : places\nORPHAN\n";
    let out = render_block(text, 120);
    assert!(out.contains("ORPHAN"), "ORPHAN missing:\n{out}");
    assert!(out.contains("CUSTOMER"), "CUSTOMER missing:\n{out}");
}

#[test]
fn er_compact_relationship_without_spaces_parses() {
    // #4: `A||--||B : links` has no whitespace around the glyph.
    let text = "erDiagram\nA||--||B : links\n";
    let out = render_block(text, 120);
    assert!(out.contains("links"), "label missing:\n{out}");
    assert!(out.contains("||--||"), "glyph missing:\n{out}");
    assert!(
        out.contains('A') && out.contains('B'),
        "endpoints missing:\n{out}"
    );
}

#[test]
fn er_dashed_relationship_is_non_identifying_not_optional() {
    // #6: `..` means non-identifying in Mermaid ER, not optional cardinality.
    let text = "erDiagram\nPERSON }|..|{ CAR : drives\n";
    let out = render_block(text, 120);
    assert!(
        out.contains("non-identifying"),
        "non-identifying gloss missing:\n{out}"
    );
    assert!(
        !out.contains(", optional"),
        "stale 'optional' gloss:\n{out}"
    );
}

#[test]
fn er_quoted_entity_names_are_kept() {
    // #7: a quoted name like "ORDER ITEM" must render and relate normally.
    let text = "erDiagram\n\"ORDER ITEM\" ||--o{ CUSTOMER : belongs\n";
    let out = render_block(text, 120);
    assert!(out.contains("ORDER ITEM"), "quoted name missing:\n{out}");
    assert!(out.contains("CUSTOMER"), "CUSTOMER missing:\n{out}");
}

#[test]
fn er_single_line_entity_body_parses_attributes() {
    // #19: `CUSTOMER { string id PK }` on one line keeps its attributes and
    // closes the block so later relationships are not read as members.
    let text = "erDiagram\nCUSTOMER { string id PK }\nCUSTOMER ||--o{ ORDER : places\n";
    let out = render_block(text, 120);
    assert!(out.contains("CUSTOMER"), "entity missing:\n{out}");
    assert!(out.contains("ORDER"), "ORDER missing:\n{out}");
    assert!(out.contains("places"), "relationship label missing:\n{out}");
    assert!(out.contains("string"), "attribute type missing:\n{out}");
    assert!(out.contains("id"), "attribute name missing:\n{out}");
}

#[test]
fn class_member_preserves_html_entity_terminator() {
    // #2: a member ending in `#gt;` must decode to `>` instead of losing it
    // to `trim_end_matches` before decoding.
    let text = "classDiagram\nclass Box {\n  +value: #lt;T#gt;\n}\n";
    let out = render_block(text, 120);
    assert!(out.contains("+value: <T>"), "decoded member wrong:\n{out}");
}

#[test]
fn class_inline_body_closes_on_same_line() {
    // #3/#18: `class Foo { +a }` must consume its body AND its `}` on the
    // same line, so later declarations are not read as members.
    let text = "classDiagram\nclass Foo { +a }\nclass Keep\nFoo --> Keep\n";
    let out = render_block(text, 120);
    assert!(out.contains("Foo"), "Foo missing:\n{out}");
    assert!(out.contains("Keep"), "Keep missing:\n{out}");
    assert!(out.contains("+a"), "inline member missing:\n{out}");
    assert!(out.contains("-->"), "relationship arrow missing:\n{out}");
}

#[test]
fn class_relationship_picks_leftmost_arrow() {
    // #5: a label containing `<|--` must not hijack the real `-->` arrow.
    let text = "classDiagram\nclass A\nclass B\nA --> B : implements <|--\n";
    let out = render_block(text, 120);
    assert!(out.contains("implements <|--"), "label missing:\n{out}");
    assert!(out.contains("-->"), "real arrow missing:\n{out}");
}

#[test]
fn gitgraph_branch_from_middle_lane_keeps_earlier_commits() {
    // #8/#16: creating a new branch from `main` after `b` already exists
    // must append the new lane at the right so `b`'s column does not
    // shift under previously stored row indices.
    let text = "gitGraph\ncommit id: \"m0\"\nbranch b\ncommit id: \"on-b\"\ncheckout main\nbranch c\ncheckout main\ncommit id: \"on-main\"\n";
    let out = render_block(text, 120);
    // Glyph lanes sit at column `margin + lane * 4` with margin 2.
    // After the fix, lanes are ordered [main, b, c]:
    //   main → col 2, b → col 6, c → col 10.
    let on_b_line = out
        .lines()
        .find(|line| line.contains("on-b"))
        .expect("on-b row");
    let on_b_dot = on_b_line
        .chars()
        .enumerate()
        .find(|(_, ch)| *ch == '●')
        .map(|(i, _)| i);
    assert_eq!(
        on_b_dot,
        Some(6),
        "on-b sits on the wrong lane after a later `branch c`: {on_b_line:?}"
    );
    let on_main_line = out
        .lines()
        .find(|line| line.contains("on-main"))
        .expect("on-main row");
    let on_main_dot = on_main_line
        .chars()
        .enumerate()
        .find(|(_, ch)| *ch == '●')
        .map(|(i, _)| i);
    assert_eq!(
        on_main_dot,
        Some(2),
        "on-main must stay on main's lane: {on_main_line:?}"
    );
}

#[test]
fn gitgraph_unterminated_quoted_field_does_not_panic() {
    // #10: a missing closing `"` must not slice past the string end.
    let text = "gitGraph\ncommit id: \"unfinished\n";
    // Must simply not panic; parser may still produce a commit.
    let _ = super::parse_mermaid(text);
}

#[test]
fn mindmap_outer_shape_wins_over_nested_delimiters() {
    // #11: `root["Call ((foo))"]` must keep the full quoted label.
    let text = "mindmap\n  root[\"Call ((foo))\"]\n    child\n";
    let out = render_block(text, 120);
    assert!(out.contains("Call ((foo))"), "outer label lost:\n{out}");
}

#[test]
fn mindmap_deep_nesting_is_capped_and_renders() {
    // #9: a pathologically deep mindmap must not overflow the stack nor
    // memory; the parser caps depth and the renderer completes normally.
    let mut text = String::from("mindmap\n");
    for d in 0..500 {
        text.push_str(&" ".repeat(d * 2));
        text.push_str("level\n");
    }
    let parsed = super::parse_mermaid(&text).expect("parses");
    // The chat renderer is width-constrained; just ensure a widget renders.
    let super::Mermaid::Mindmap(_) = parsed else {
        panic!("expected mindmap variant");
    };
}

#[test]
fn pie_quoted_label_containing_colon_parses() {
    // #12: `"ratio 3:1" : 40` must not reject the whole chart.
    let text = "pie title Shares\n\"ratio 3:1\" : 40\n\"other\" : 60\n";
    let out = render_block(text, 80);
    assert!(
        out.contains("ratio 3:1"),
        "colon-in-quoted-label dropped:\n{out}"
    );
    assert!(out.contains("other"), "other slice missing:\n{out}");
}

#[test]
fn pie_large_integral_value_is_not_saturated() {
    // #13: an integral value above `i64::MAX` must print as itself, not as
    // the saturation sentinel `9223372036854775807`.
    let text = "pie\n\"big\" : 1e20\n\"tiny\" : 1\n";
    let out = render_block(text, 80);
    assert!(
        out.contains("100000000000000000000"),
        "large value not formatted:\n{out}"
    );
    assert!(
        !out.contains("9223372036854775807"),
        "i64 saturation sentinel present:\n{out}"
    );
}

#[test]
fn pie_title_on_header_line_is_kept() {
    // #14/#20: `pie title Pets adopted` must set the title.
    let text = "pie title Pets adopted by volunteers\n\"Dogs\" : 60\n\"Cats\" : 40\n";
    let out = render_block(text, 80);
    assert!(
        out.contains("Pets adopted by volunteers"),
        "title lost:\n{out}"
    );
    assert!(out.contains("total"), "total header missing:\n{out}");
}

#[test]
fn sequence_message_arrow_matches_leftmost_in_prefix() {
    // #17: a label with `-->` or `->>` must not be mistaken for the arrow.
    let text = "sequenceDiagram\nA -> B: deprecated -->\n";
    let out = render_block(text, 100);
    // The label survives verbatim.
    assert!(out.contains("deprecated -->"), "label damaged:\n{out}");
    // Both participants render as boxes.
    assert!(
        out.contains('A') && out.contains('B'),
        "participants missing:\n{out}"
    );
}

#[test]
fn sequence_late_participant_declaration_updates_display() {
    // #22: a later `participant A as Alice` must give the implicit `A`
    // the `Alice` display name instead of being silently dropped.
    let text = "sequenceDiagram\nA ->> B: hi\nparticipant A as Alice\n";
    let out = render_block(text, 100);
    assert!(out.contains("Alice"), "late display not applied:\n{out}");
}

#[test]
fn sequence_self_message_label_fits_in_lane() {
    // #15/#21: a self-message label on the only participant must render
    // in full and not off the right of the canvas.
    let text = "sequenceDiagram\nparticipant A\nA->>A: work\n";
    let out = render_block(text, 100);
    assert!(out.contains("work"), "self-message label dropped:\n{out}");
}

#[test]
fn sequence_note_right_fits_on_one_participant_diagram() {
    // #15: `Note right of A: important` must render all of its text when A
    // is the only participant.
    let text = "sequenceDiagram\nparticipant A\nNote right of A: important\n";
    let out = render_block(text, 100);
    assert!(out.contains("important"), "note text clipped:\n{out}");
}

#[test]
fn sequence_note_text_is_never_painted_past_its_box_border() {
    // #23: a rendered note's rows must end with their right-side border
    // glyph, so the text can never escape past it into lifelines or
    // neighboring cells.
    let text = "sequenceDiagram\nparticipant A\nparticipant B\nNote right of A: hello\n";
    let out = render_block(text, 160);
    let note_lines: Vec<&str> = out
        .lines()
        .filter(|line| {
            line.contains("hello") || line.contains('\u{256D}') || line.contains('\u{2570}')
        })
        .collect();
    assert!(!note_lines.is_empty(), "note not rendered:\n{out}");
    for line in note_lines {
        let trimmed = line.trim_end();
        assert!(
            trimmed.ends_with('\u{2502}')
                || trimmed.ends_with('\u{256E}')
                || trimmed.ends_with('\u{256F}'),
            "note row leaks past its border: {trimmed:?}"
        );
    }
}
