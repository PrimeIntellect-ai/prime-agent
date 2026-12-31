use super::*;

#[test]
fn prime_theme_resolves() {
    let theme = Theme::builtin("prime", ColorMode::TrueColor);
    let accent = theme.fg_style(ThemeColor::Accent);
    match accent.fg {
        Some(Color::Rgb(0x7c, 0x6f, 0xaf)) => {}
        other => panic!("unexpected accent {other:?}"),
    }
    let panel = theme.bg_style(ThemeBg::ToolPanelBg);
    assert!(matches!(panel.bg, Some(Color::Rgb(0x0d, 0x0d, 0x10))));
}

#[test]
fn rgb_to_256_gray() {
    assert_eq!(rgb_to_256((0, 0, 0)), 16);
    assert_eq!(rgb_to_256((255, 255, 255)), 231);
}

#[test]
fn var_reference_resolves() {
    let theme = Theme::builtin("prime", ColorMode::Color256);
    let accent = theme.fg_style(ThemeColor::Accent);
    assert!(matches!(accent.fg, Some(Color::Indexed(_))));
}

#[test]
fn background_parses_strict_six_hex_after_var_resolution() {
    let json = serde_json::from_str::<ThemeJson>(
        r##"{
                "name": "custom",
                "vars": { "canvas": "#0A0B0C" },
                "colors": { "background": "canvas", "text": "#f4f4f5" }
            }"##,
    )
    .expect("valid theme json");
    let theme = Theme::from_json(&json, ColorMode::TrueColor);
    assert_eq!(theme.background_rgb(), Some((0x0a, 0x0b, 0x0c)));
}

#[test]
fn the_selection_style_is_the_hover_color_never_the_accent() {
    let theme = Theme::builtin("prime", ColorMode::TrueColor);
    assert_eq!(
        theme.selection_row_style(),
        theme.hover_row_style(),
        "prime: the selection paints the hover's own band — the one-color ruling"
    );
    assert_ne!(
        theme.selection_row_style().bg,
        theme.fg_style(ThemeColor::Accent).fg,
        "the accent never rides the selection band"
    );
    let json = serde_json::from_str::<ThemeJson>(
        r##"{
                "name": "loud-accent",
                "colors": { "text": "#f4f4f5", "accent": "#ff00ff", "selectedBg": "#222226" }
            }"##,
    )
    .expect("valid theme json");
    let loud = Theme::from_json(&json, ColorMode::TrueColor);
    assert_eq!(
        loud.selection_row_style().bg,
        loud.hover_row_style().bg,
        "the accent stays out of the band even when it is loud"
    );
    let bare = serde_json::from_str::<ThemeJson>(
        r##"{ "name": "bare", "colors": { "text": "#f4f4f5" } }"##,
    )
    .expect("valid theme json");
    let bare = Theme::from_json(&bare, ColorMode::TrueColor);
    assert_eq!(
        bare.selection_row_style().bg,
        Some(crate::onboarding::highlight_wash(&bare)),
        "with no resolvable band, the wash keeps the selected row readable"
    );
    let empty_slot = serde_json::from_str::<ThemeJson>(
        r##"{
                "name": "empty-slot",
                "colors": { "text": "#f4f4f5", "selectedBg": "" }
            }"##,
    )
    .expect("valid theme json");
    let empty_slot = Theme::from_json(&empty_slot, ColorMode::TrueColor);
    assert_eq!(empty_slot.bg_color(ThemeBg::SelectedBg), Some(Color::Reset));
    assert_eq!(
        empty_slot.selection_row_style().bg,
        Some(crate::onboarding::highlight_wash(&empty_slot)),
        "an empty selectedBg never paints Reset"
    );
}

#[test]
fn soft_selection_reads_off_the_editor_surface() {
    for name in ["prime", "dark", "light"] {
        for mode in [ColorMode::TrueColor, ColorMode::Color256] {
            let theme = Theme::builtin(name, mode);
            let wash = theme
                .soft_selection_style()
                .bg
                .expect("the selection wash paints a background");
            let surface = theme
                .bg_color(ThemeBg::UserMessageBg)
                .expect("the editor surface resolves");
            let (Some(wash_lum), Some(surface_lum)) =
                (quantized_luminance(wash), quantized_luminance(surface))
            else {
                panic!("{name}/{mode:?}: wash and surface must both evaluate");
            };
            assert!(
                    (wash_lum - surface_lum).abs() >= SELECTION_MIN_LUMINANCE_DELTA - 1.0,
                    "{name}/{mode:?}: wash {wash:?} lum {wash_lum:.2} vs surface {surface:?} lum {surface_lum:.2}"
                );
        }
    }
}

#[test]
fn soft_selection_pins_the_contrast_ladder_values() {
    let prime = Theme::builtin("prime", ColorMode::TrueColor);
    assert_eq!(
        prime.soft_selection_style().bg,
        Some(Color::Rgb(54, 54, 58))
    );
    let prime256 = Theme::builtin("prime", ColorMode::Color256);
    assert_eq!(
        prime256.soft_selection_style().bg,
        Some(Color::Indexed(237))
    );
    let dark = Theme::builtin("dark", ColorMode::TrueColor);
    assert_eq!(dark.soft_selection_style().bg, Some(Color::Rgb(80, 80, 95)));
    let dark256 = Theme::builtin("dark", ColorMode::Color256);
    assert_eq!(dark256.soft_selection_style().bg, Some(Color::Indexed(244)));
    let light = Theme::builtin("light", ColorMode::TrueColor);
    assert_eq!(
        light.soft_selection_style().bg,
        Some(Color::Rgb(202, 202, 218))
    );
    let light256 = Theme::builtin("light", ColorMode::Color256);
    assert_eq!(
        light256.soft_selection_style().bg,
        Some(Color::Indexed(251))
    );
}

#[test]
fn soft_selection_keeps_the_plain_selection_without_a_blend_base() {
    let json = serde_json::from_str::<ThemeJson>(
        r##"{
                "name": "ansi",
                "colors": {
                    "selectedBg": 4,
                    "userMessageBg": "#1a1a1f"
                }
            }"##,
    )
    .expect("valid theme json");
    let theme = Theme::from_json(&json, ColorMode::TrueColor);
    assert_eq!(
        theme.soft_selection_style().bg,
        theme.bg_style(ThemeBg::SelectedBg).bg
    );
}

#[test]
fn background_stays_none_for_non_six_hex_shapes() {
    for raw in ["\"\"", "\"#abc\"", "\"5\"", "17", "null"] {
        let json: ThemeJson = serde_json::from_str(&format!(
            r#"{{ "name": "custom", "colors": {{ "background": {raw} }} }}"#
        ))
        .expect("valid theme json");
        let theme = Theme::from_json(&json, ColorMode::TrueColor);
        assert_eq!(theme.background_rgb(), None, "background {raw}");
    }
}

#[test]
fn the_hover_band_and_the_selection_share_one_color() {
    for name in ["prime", "dark", "light"] {
        for mode in [ColorMode::TrueColor, ColorMode::Color256] {
            let theme = Theme::builtin(name, mode);
            let hover = theme.hover_row_style();
            let selection = theme.selection_row_style();
            assert_eq!(
                hover.bg,
                theme.soft_selection_style().bg,
                "{name}/{mode:?}: the hover is the one light wash"
            );
            assert_eq!(
                hover.bg, selection.bg,
                "{name}/{mode:?}: the selection paints the hover's own band color"
            );
            assert!(
                selection.add_modifier.is_empty(),
                "{name}/{mode:?}: the selection carries no modifiers"
            );
            let band = hover.bg.expect("the hover paints a background");
            let band_lum = quantized_luminance(band)
                .unwrap_or_else(|| panic!("{name}/{mode:?}: the band must evaluate"));
            let surface = theme
                .bg_color(ThemeBg::UserMessageBg)
                .and_then(quantized_luminance)
                .expect("the editor surface evaluates");
            assert!(
                (band_lum - surface).abs() >= SELECTION_MIN_LUMINANCE_DELTA - 1.0,
                "{name}/{mode:?}: the light band reads off its surface"
            );
        }
    }
}

#[test]
fn the_hover_band_splits_on_grapheme_clusters() {
    let theme = Theme::builtin("prime", ColorMode::TrueColor);
    let combining = "e\u{301}x";
    let wide = "\u{4e2d}y";
    let mut line = vec![crate::Span::raw(combining), crate::Span::raw(wide)];
    theme.paint_hover_band(&mut line, 1..3);
    assert_eq!(flat(&line), format!("{combining}{wide}"));
    assert_eq!(
        line[0].content, "e\u{301}",
        "the combining mark keeps its base"
    );
    assert_eq!(line[1].content, "x");
    assert_eq!(line[2].content, "\u{4e2d}", "the wide glyph stays whole");
    assert_eq!(line[3].content, "y");
    assert_eq!(
        line[0].style.bg, None,
        "the cluster before the band stays bare"
    );
    assert_eq!(
        line[1].style.bg,
        theme.hover_row_style().bg,
        "the covered plain cell bands"
    );
    assert_eq!(
        line[2].style.bg,
        theme.hover_row_style().bg,
        "the wide glyph at the band's end bands with it"
    );
    assert_eq!(line[3].style.bg, None, "the tail stays bare");
}

#[test]
fn the_hover_band_covers_its_columns_and_never_demotes_the_selection() {
    let theme = Theme::builtin("prime", ColorMode::TrueColor);
    let mut line = vec![
        crate::Span::raw("plain "),
        crate::Span::styled("focused".to_string(), theme.selection_row_style()),
        crate::Span::raw(" tail"),
    ];
    theme.paint_hover_band(&mut line, 3..10);
    let widths = span_width(&line);
    assert_eq!(
        widths,
        vec![3, 3, 4, 3, 5],
        "the straddling spans split at the band edges"
    );
    assert_eq!(flat(&line), "plain focused tail");
    assert_eq!(
        line[0].style.bg, None,
        "the cells outside the band stay bare"
    );
    assert_eq!(
        line[1].style.bg,
        theme.hover_row_style().bg,
        "the covered plain cells gain the light band"
    );
    assert_eq!(
        line[2].style.bg,
        theme.selection_row_style().bg,
        "the selection's own cells keep their band under the hover"
    );
    assert_eq!(
        line[3].style.bg,
        theme.selection_row_style().bg,
        "the focused cells keep the selection band"
    );
    assert_eq!(line[4].style.bg, None, "the tail stays bare");
}

fn flat(line: &crate::Line) -> String {
    line.iter().map(|s| s.content.as_str()).collect()
}

fn span_width(line: &crate::Line) -> Vec<usize> {
    line.iter()
        .map(|s| crate::width::str_width(&s.content))
        .collect()
}

#[test]
fn custom_theme_loads_from_resolved_paths_first_wins() {
    let dir = tempfile::tempdir().unwrap();
    let user_dir = dir.path().join("user");
    let proj_dir = dir.path().join("project");
    let cli_file = dir.path().join("light2.json");
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::create_dir_all(&proj_dir).unwrap();

    let make_theme = |name: &str, accent: &str| {
        let mut doc: serde_json::Value =
            serde_json::from_str(pa_types::themes::builtin_theme_json("light").unwrap()).unwrap();
        doc["name"] = serde_json::json!(name);
        doc["colors"]["accent"] = serde_json::json!(accent);
        doc.to_string()
    };

    let user_theme = user_dir.join("light2.json");
    let proj_theme = proj_dir.join("proj.json");
    std::fs::write(&user_theme, make_theme("light2", "#112233")).unwrap();
    std::fs::write(&proj_theme, make_theme("proj", "#445566")).unwrap();
    // The same stem as the user theme: the earlier path must win the key.
    std::fs::write(&cli_file, make_theme("light2", "#778899")).unwrap();

    // 1. Default (empty) context resolves only built-ins.
    let empty = ThemeLoadContext::default();
    assert!(
        load_theme_with_context("light2", ColorMode::TrueColor, &empty)
            .warning
            .is_some()
    );

    // 2. Discovered files & directories appear in available_theme_names and load cleanly.
    let ctx_resolved = ThemeLoadContext::from_paths(vec![proj_theme, user_dir]);
    let loaded = load_theme_with_context("light2", ColorMode::TrueColor, &ctx_resolved);
    assert!(loaded.warning.is_none());
    assert_eq!(
        loaded.theme.fg_style(ThemeColor::Accent).fg,
        Some(Color::Rgb(0x11, 0x22, 0x33))
    );
    let available = available_theme_names(&ctx_resolved);
    assert!(available.contains(&"light2".to_string()));
    assert!(available.contains(&"proj".to_string()));

    // 3. Earlier (higher-precedence) path wins on duplicate names.
    let ctx_override = ThemeLoadContext::from_paths(vec![cli_file, user_theme]);
    let loaded_override = load_theme_with_context("light2", ColorMode::TrueColor, &ctx_override);
    assert!(loaded_override.warning.is_none());
    assert_eq!(
        loaded_override.theme.fg_style(ThemeColor::Accent).fg,
        Some(Color::Rgb(0x77, 0x88, 0x99))
    );
    let missing_proj = load_theme_with_context("proj", ColorMode::TrueColor, &ctx_override);
    assert!(missing_proj
        .warning
        .as_deref()
        .is_some_and(|w| w.contains(r#"Unknown theme "proj""#)));
}

#[test]
fn discovered_themes_are_keyed_by_file_stem_like_ts() {
    // The copy-a-built-in flow: `cp dark.json themes/mytheme.json` then
    // `"theme": "mytheme"` works in TS (`loadThemeJson` resolves
    // `<customThemesDir>/<name>.json`), so the key is the file stem, not
    // the JSON `name` (here still "dark").
    let dir = tempfile::tempdir().unwrap();
    let themes_dir = dir.path().join("themes");
    std::fs::create_dir_all(&themes_dir).unwrap();
    let copied = themes_dir.join("mytheme.json");
    std::fs::write(
        &copied,
        pa_types::themes::builtin_theme_json("dark").unwrap(),
    )
    .unwrap();

    let ctx = ThemeLoadContext::from_paths(vec![themes_dir]);
    let loaded = load_theme_with_context("mytheme", ColorMode::TrueColor, &ctx);
    assert!(loaded.warning.is_none());
    assert_eq!(
        loaded.theme.fg_style(ThemeColor::Accent).fg,
        Theme::builtin("dark", ColorMode::TrueColor)
            .fg_style(ThemeColor::Accent)
            .fg,
        "the stem-keyed file loads"
    );

    // The file surfaces under its stem in `/settings` (the JSON `name`
    // "dark" never hides the copy behind the built-in).
    let available = available_theme_names(&ctx);
    assert!(
        available.contains(&"mytheme".to_string()),
        "the stem-keyed file is selectable: {available:?}"
    );
}

#[test]
fn unknown_and_corrupt_themes_warn_and_fall_back_to_prime() {
    let dir = tempfile::tempdir().unwrap();
    let bad_file = dir.path().join("broken.json");
    std::fs::write(&bad_file, "{not valid json").unwrap();

    let ctx = ThemeLoadContext::from_paths(vec![bad_file]);
    let unknown = load_theme_with_context("doesnotexist", ColorMode::TrueColor, &ctx);
    assert!(unknown
        .warning
        .as_deref()
        .is_some_and(|w| w.contains(r#"Unknown theme "doesnotexist""#)));
    assert_eq!(
        unknown.theme.fg_style(ThemeColor::Accent).fg,
        Theme::builtin("prime", ColorMode::TrueColor)
            .fg_style(ThemeColor::Accent)
            .fg
    );

    let corrupt = load_theme_with_context("broken", ColorMode::TrueColor, &ctx);
    assert!(corrupt
        .warning
        .as_deref()
        .is_some_and(|w| w.contains(r#"Failed to load theme "broken""#)));
}

#[test]
fn non_ascii_hex_color_does_not_panic_when_loading_custom_theme() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("non-ascii.json");
    std::fs::write(
        &file,
        r##"{
                "name": "non-ascii",
                "colors": {
                    "accent": "#a€bc",
                    "muted": "#€",
                    "text": "#112233"
                }
            }"##,
    )
    .unwrap();

    let ctx = ThemeLoadContext::from_paths(vec![file]);
    let loaded = load_theme_with_context("non-ascii", ColorMode::TrueColor, &ctx);
    assert!(loaded.warning.is_none());
    assert_eq!(loaded.theme.fg_style(ThemeColor::Accent).fg, None);
    assert_eq!(loaded.theme.fg_style(ThemeColor::Muted).fg, None);
    assert_eq!(
        loaded.theme.fg_style(ThemeColor::Text).fg,
        Some(Color::Rgb(0x11, 0x22, 0x33))
    );
}
