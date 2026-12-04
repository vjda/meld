//! Ports of test/test_style.py, test/test_style_schemes.py and the
//! meld.style parts of test/test_diffpalette.py.

use std::collections::BTreeSet;

use meld_config::{
    ChunkColors, ChunkTag, ColorModel, DiffColorMode, DiffColors, DiffSide, PaletteTag, Rgba,
    SchemeManager, StyleAttr, StyleScheme, Theme, Underline, Variant, get_diff_palette,
};

const BASE_XML: &str = include_str!("../../../data/styles/meld-base.style-scheme.xml.in");

fn scheme_xml(id: &str) -> &'static str {
    match id {
        "meld-base" => BASE_XML,
        "meld-dark" => include_str!("../../../data/styles/meld-dark.style-scheme.xml.in"),
        "meld-lens-light" => {
            include_str!("../../../data/styles/meld-lens-light.style-scheme.xml.in")
        }
        "meld-lens-dark" => include_str!("../../../data/styles/meld-lens-dark.style-scheme.xml.in"),
        "meld-monokai" => include_str!("../../../data/styles/meld-monokai.style-scheme.xml.in"),
        "meld-github-light" => {
            include_str!("../../../data/styles/meld-github-light.style-scheme.xml.in")
        }
        "meld-github-dark" => {
            include_str!("../../../data/styles/meld-github-dark.style-scheme.xml.in")
        }
        "meld-jetbrains-islands-light" => {
            include_str!("../../../data/styles/meld-jetbrains-islands-light.style-scheme.xml.in")
        }
        "meld-jetbrains-islands-dark" => {
            include_str!("../../../data/styles/meld-jetbrains-islands-dark.style-scheme.xml.in")
        }
        "meld-gruvbox-dark-medium" => {
            include_str!("../../../data/styles/meld-gruvbox-dark-medium.style-scheme.xml.in")
        }
        "meld-catppuccin-mocha" => {
            include_str!("../../../data/styles/meld-catppuccin-mocha.style-scheme.xml.in")
        }
        "meld-tokyo-night" => {
            include_str!("../../../data/styles/meld-tokyo-night.style-scheme.xml.in")
        }
        "meld-dracula" => {
            include_str!("../../../data/styles/meld-dracula.style-scheme.xml.in")
        }
        "meld-nord" => {
            include_str!("../../../data/styles/meld-nord.style-scheme.xml.in")
        }
        _ => unreachable!(),
    }
}

/// Bundled schemes, with their name, variant and the metadata key and
/// scheme ID of their other variant.
const BUNDLED_SCHEMES: [(&str, &str, &str, &str, &str); 7] = [
    (
        "meld-lens-light",
        "Meld Lens Light",
        "light",
        "dark-variant",
        "meld-lens-dark",
    ),
    (
        "meld-lens-dark",
        "Meld Lens Dark",
        "dark",
        "light-variant",
        "meld-lens-light",
    ),
    (
        "meld-monokai",
        "Monokai (PyCharm)",
        "dark",
        "light-variant",
        "meld-lens-light",
    ),
    (
        "meld-github-light",
        "GitHub Light Default",
        "light",
        "dark-variant",
        "meld-github-dark",
    ),
    (
        "meld-github-dark",
        "GitHub Dark Default",
        "dark",
        "light-variant",
        "meld-github-light",
    ),
    (
        "meld-jetbrains-islands-light",
        "JetBrains Islands Light",
        "light",
        "dark-variant",
        "meld-jetbrains-islands-dark",
    ),
    (
        "meld-jetbrains-islands-dark",
        "JetBrains Islands Dark",
        "dark",
        "light-variant",
        "meld-jetbrains-islands-light",
    ),
];
const PAIRED_SCHEMES: [&str; 6] = [
    "meld-lens-light",
    "meld-lens-dark",
    "meld-github-light",
    "meld-github-dark",
    "meld-jetbrains-islands-light",
    "meld-jetbrains-islands-dark",
];

const SYNTAX_STYLES: [&str; 20] = [
    "text",
    "selection",
    "current-line",
    "line-numbers",
    "bracket-match",
    "search-match",
    "def:comment",
    "def:doc-comment",
    "def:string",
    "def:keyword",
    "def:type",
    "def:function",
    "def:number",
    "def:constant",
    "def:preprocessor",
    "def:special-char",
    "def:operator",
    "def:identifier",
    "def:error",
    "def:note",
];

/// Style names a scheme file defines itself.
fn style_names(xml: &str) -> BTreeSet<String> {
    xml.lines()
        .filter_map(|l| l.trim().strip_prefix("<style name=\""))
        .map(|rest| rest[..rest.find('"').unwrap()].to_string())
        .collect()
}

fn manager() -> SchemeManager {
    SchemeManager::builtin()
}

fn scheme(id: &str) -> StyleScheme {
    manager()
        .get(id)
        .unwrap_or_else(|| panic!("no scheme {id}"))
}

// test_style_schemes.py

#[test]
fn paired_schemes_follow_the_interface_variant() {
    let manager = manager();
    let mut settings = meld_config::Settings::default();
    assert_eq!(settings.style_scheme, "meld-monokai");
    let choices = manager.list();
    for (light, dark) in [
        (
            ("meld-github-light", "GitHub Light Default"),
            ("meld-github-dark", "GitHub Dark Default"),
        ),
        (
            ("meld-jetbrains-islands-light", "JetBrains Islands Light"),
            ("meld-jetbrains-islands-dark", "JetBrains Islands Dark"),
        ),
    ] {
        for (id, name) in [light, dark] {
            assert!(
                choices
                    .iter()
                    .any(|choice| choice.id == id && choice.name == name),
                "missing {name} in scheme list"
            );
            settings.style_scheme = id.into();
            for (dark_ui, expected) in [(false, light.0), (true, dark.0)] {
                assert_eq!(
                    Theme::from_settings(&manager, &settings, dark_ui)
                        .scheme()
                        .id(),
                    expected,
                    "selected {id}"
                );
            }
        }
    }
}

#[test]
fn jetbrains_islands_maps_the_orca_palette() {
    use StyleAttr::{Background as Bg, Foreground as Fg};

    let manager = manager();
    for (variant, editor, keyword, insert, delete) in [
        (
            "light",
            "#ffffff",
            "#0033b3",
            ("#d7f0d7", "#55a76a"),
            ("#e4e4e4", "#818594"),
        ),
        (
            "dark",
            "#191a1c",
            "#cf8e6d",
            ("#294436", "#549159"),
            ("#484a4a", "#868a91"),
        ),
    ] {
        let id = format!("meld-jetbrains-islands-{variant}");
        let theme = Theme::from_scheme(&manager, scheme(&id));
        assert_eq!(theme.color("text", Bg).to_hex(), editor, "{id}");
        assert_eq!(theme.color("def:keyword", Fg).to_hex(), keyword, "{id}");

        let colors = theme.diff_colors(DiffColorMode::SchemeChanges, None);
        for (actual, (fill, line)) in [(colors.insert, insert), (colors.delete, delete)] {
            assert_eq!(actual.fill.to_hex(), fill, "{id}");
            assert_eq!(actual.line.to_hex(), line, "{id}");
        }
    }
}

const STANDALONE_DARK_SCHEMES: [(&str, &str, &str); 5] = [
    ("meld-gruvbox-dark-medium", "Gruvbox Dark Medium", "#282828"),
    ("meld-catppuccin-mocha", "Catppuccin Mocha", "#1e1e2e"),
    ("meld-tokyo-night", "Tokyo Night", "#1a1b26"),
    ("meld-dracula", "Dracula", "#282a36"),
    ("meld-nord", "Nord", "#2e3440"),
];

fn bundled_scheme_ids() -> impl Iterator<Item = &'static str> {
    BUNDLED_SCHEMES
        .map(|(id, ..)| id)
        .into_iter()
        .chain(STANDALONE_DARK_SCHEMES.map(|(id, ..)| id))
}

#[test]
fn standalone_dark_schemes_are_selectable_in_both_interface_modes() {
    let manager = manager();
    let choices = manager.list();
    for (id, name, background) in STANDALONE_DARK_SCHEMES {
        assert!(
            choices
                .iter()
                .any(|choice| choice.id == id && choice.name == name),
            "missing {name} in scheme list"
        );
        for dark_ui in [false, true] {
            let theme = Theme::new(&manager, id, dark_ui);
            assert_eq!(theme.scheme().id(), id);
            assert_eq!(theme.scheme().variant(), Some(Variant::Dark));
            assert_eq!(
                theme.color("text", StyleAttr::Background).to_hex(),
                background
            );
        }
    }
}

#[test]
fn scheme_loads() {
    let manager = manager();
    for (id, name, variant, other_key, other_id) in BUNDLED_SCHEMES {
        let scheme = manager.get(id).unwrap();
        assert_eq!(scheme.name(), name);
        assert!(manager.ids().contains(&id.to_string()));

        // Variant metadata lets adapt() switch with dark mode
        assert_eq!(scheme.metadata("variant"), Some(variant));
        assert_eq!(scheme.metadata(other_key), Some(other_id));
        let other = manager.get(other_id).unwrap();
        if PAIRED_SCHEMES.contains(&id) {
            assert_eq!(other.metadata(&format!("{variant}-variant")), Some(id));
        }
    }
}

#[test]
fn scheme_defines_meld_styles() {
    let base = scheme("meld-base");
    let base_styles = style_names(BASE_XML);
    let meld_styles: Vec<&String> = base_styles
        .iter()
        .filter(|n| n.starts_with("meld:"))
        .collect();
    assert!(!meld_styles.is_empty());

    for id in bundled_scheme_ids() {
        let scheme = scheme(id);
        let scheme_styles = style_names(scheme_xml(id));
        for name in &meld_styles {
            assert!(scheme_styles.contains(*name), "{id} lacks {name}");
        }
        assert!(scheme_styles.contains("map-overlay"));

        // Every colour attribute that meld-base sets must resolve to a
        // colour, since the theme looks these up directly.
        for name in &meld_styles {
            let base_style = base.style(name).unwrap();
            let style = scheme.style(name).unwrap_or_else(|| panic!("{id} {name}"));
            for attr in [
                StyleAttr::Foreground,
                StyleAttr::Background,
                StyleAttr::LineBackground,
            ] {
                if base_style.color(attr).is_none() {
                    continue;
                }
                assert!(
                    style.color(attr).is_some(),
                    "{id} {name} is missing {attr:?}"
                );
            }
        }
    }
}

/// Bundled schemes must resolve every colour attribute they write,
/// including the "#rgba(…)" ones.
#[test]
fn bundled_schemes_resolve_all_their_colours() {
    for id in ["meld-base", "meld-dark"]
        .into_iter()
        .chain(bundled_scheme_ids())
    {
        let xml = scheme_xml(id);
        let scheme = scheme(id);
        for name in style_names(xml) {
            let line = xml
                .lines()
                .find(|l| l.contains(&format!("name=\"{name}\"")))
                .unwrap();
            let style = scheme.style(&name).unwrap();
            for (attr, key) in [
                (StyleAttr::Foreground, " foreground="),
                (StyleAttr::Background, " background="),
                (StyleAttr::LineBackground, " line-background="),
            ] {
                if line.contains(key) {
                    assert!(style.color(attr).is_some(), "{id} {name} {key}");
                }
            }
        }
    }
    let highlight = scheme("meld-base")
        .style("meld:current-line-highlight")
        .unwrap();
    assert_eq!(highlight.background.unwrap().to_rgba8(), [255, 255, 0, 64]);
    let overlay = scheme("meld-lens-dark").style("map-overlay").unwrap();
    assert_eq!(overlay.background.unwrap().to_rgba8(), [200, 200, 200, 64]);
}

#[test]
fn scheme_defines_syntax_styles() {
    for id in bundled_scheme_ids() {
        let scheme = scheme(id);
        for name in SYNTAX_STYLES {
            assert!(scheme.style(name).is_some(), "{id} {name}");
        }
    }
}

#[test]
fn red_green_scheme_diff_colours() {
    for id in [
        "meld-lens-light",
        "meld-lens-dark",
        "meld-monokai",
        "meld-github-light",
        "meld-github-dark",
    ] {
        let scheme = scheme(id);
        let insert = scheme
            .style("meld:insert")
            .unwrap()
            .line_background
            .unwrap();
        assert!(insert.g > insert.r && insert.g > insert.b, "{id}");
        let delete = scheme
            .style("meld:delete")
            .unwrap()
            .line_background
            .unwrap();
        assert!(delete.r > delete.g && delete.r > delete.b, "{id}");
    }
}

#[test]
fn scheme_dark_detection() {
    for (id, _, variant, ..) in BUNDLED_SCHEMES {
        assert_eq!(scheme(id).is_dark(), variant == "dark", "{id}");
        let expected = if variant == "dark" {
            Variant::Dark
        } else {
            Variant::Light
        };
        assert_eq!(scheme(id).variant(), Some(expected));
    }
    assert!(!scheme("meld-base").is_dark());
    assert!(scheme("meld-dark").is_dark());
}

/// Colours from the PyCharm-monokai theme, as (foreground, bold, italic).
const MONOKAI_STYLES: [(&str, &str, bool, bool); 19] = [
    ("text", "#ffffff", false, false),
    ("def:keyword", "#66d9ef", true, false),
    ("def:builtin", "#66d9ef", false, false),
    ("def:comment", "#75715e", false, false),
    ("def:doc-comment", "#e6db74", false, true),
    ("def:doc-comment-element", "#e6db74", true, true),
    ("def:string", "#e6db74", false, false),
    ("def:special-char", "#ae81ff", false, false),
    ("def:number", "#ae81ff", false, false),
    ("def:operator", "#f92672", false, false),
    ("def:function", "#a6e22e", false, false),
    ("python:keyword", "#66d9ef", true, false),
    ("python:builtin-function", "#66d9ef", false, false),
    ("python:function-name", "#a6e22e", true, false),
    ("python:class-name", "#ffffff", true, false),
    ("python:decorator", "#a6e22e", false, false),
    ("python:special-variable", "#fd971f", false, false),
    ("python:multiline-string", "#e6db74", false, true),
    ("python:escaped-char", "#ae81ff", false, false),
];

#[test]
fn monokai_style_colours() {
    let scheme = scheme("meld-monokai");
    for (id, foreground, bold, italic) in MONOKAI_STYLES {
        let style = scheme.style(id).unwrap();
        assert_eq!(style.foreground.unwrap().to_hex(), foreground, "{id}");
        assert_eq!(style.is_bold(), bold, "{id}");
        assert_eq!(style.is_italic(), italic, "{id}");
    }
}

#[test]
fn monokai_editor_colours() {
    let scheme = scheme("meld-monokai");
    for (id, attr, colour) in [
        ("text", StyleAttr::Background, "#2b2b2b"),
        ("selection", StyleAttr::Background, "#214283"),
        ("current-line", StyleAttr::Background, "#323232"),
        ("line-numbers", StyleAttr::Foreground, "#606366"),
        ("line-numbers", StyleAttr::Background, "#313335"),
        ("bracket-match", StyleAttr::Background, "#344134"),
        ("search-match", StyleAttr::Background, "#40332b"),
    ] {
        let style = scheme.style(id).unwrap();
        assert_eq!(style.color(attr).unwrap().to_hex(), colour, "{id} {attr:?}");
    }
    assert_eq!(
        scheme.style("def:error").unwrap().underline,
        Some(Underline::Error)
    );
    assert!(scheme.style("def:deletion").unwrap().is_strikethrough());
}

// test_diffpalette.py: meld.style integration

const PALETTES: [DiffColorMode; 6] = [
    DiffColorMode::RedGreen,
    DiffColorMode::Colorblind,
    DiffColorMode::RedGreenBlue,
    DiffColorMode::BlueOrange,
    DiffColorMode::PurpleGreen,
    DiffColorMode::HighContrast,
];
const SIDES: [Option<DiffSide>; 3] = [None, Some(DiffSide::Old), Some(DiffSide::New)];

fn theme(id: &str) -> Theme {
    Theme::new(&manager(), id, false)
}

/// `get_common_theme()` as it was before diff palettes.
fn old_common_theme(theme: &Theme) -> DiffColors {
    let c = |name: &str, attr| theme.color(name, attr);
    let chunk = |name: &str| ChunkColors {
        fill: c(name, StyleAttr::Background),
        line: c(name, StyleAttr::LineBackground),
    };
    DiffColors {
        insert: chunk("meld:insert"),
        delete: chunk("meld:insert"),
        replace: chunk("meld:replace"),
        conflict: chunk("meld:conflict"),
        error: chunk("meld:error"),
        inline: c("meld:inline", StyleAttr::Background),
        focus_highlight: c("meld:current-line-highlight", StyleAttr::Foreground),
        current_chunk_highlight: c("meld:current-chunk-highlight", StyleAttr::Background),
        overscroll: c("meld:overscroll", StyleAttr::Background),
        current_line_highlight: c("meld:current-line-highlight", StyleAttr::Background),
        syncpoint_outline: c("meld:syncpoint-outline", StyleAttr::Foreground),
        dimmed: c("meld:dimmed", StyleAttr::Foreground),
    }
}

#[test]
fn scheme_setting_keeps_scheme_colours() {
    for id in [
        "meld-base",
        "meld-dark",
        "meld-lens-light",
        "meld-lens-dark",
    ] {
        // Each scheme as is, without adapting to the UI variant
        let theme = Theme::from_scheme(&manager(), scheme(id));
        for side in SIDES {
            let colors = theme.diff_colors(DiffColorMode::Scheme, side);
            assert_eq!(colors, old_common_theme(&theme), "{id} {side:?}");
            assert_eq!(colors, theme.scheme_diff_colors());
        }
    }
}

#[test]
fn palette_setting_overrides_chunk_colours() {
    for palette in PALETTES {
        for (id, dark) in [
            ("meld-base", false),
            ("meld-dark", true),
            ("meld-lens-dark", true),
        ] {
            let theme = Theme::from_scheme(&manager(), scheme(id));
            assert_eq!(theme.is_dark(), dark, "{id}");
            for side in SIDES {
                let expected = get_diff_palette(palette, dark, side).unwrap();
                let colors = theme.diff_colors(palette, side);
                let old = old_common_theme(&theme);

                for tag in PaletteTag::ALL {
                    let tone = expected.tone(tag);
                    let chunk = match tag {
                        PaletteTag::Insert => colors.insert,
                        PaletteTag::Delete => colors.delete,
                        PaletteTag::Replace => colors.replace,
                    };
                    assert!(chunk.fill.approx_eq(Rgba::parse(tone.fill).unwrap()));
                    assert!(chunk.line.approx_eq(Rgba::parse(tone.line).unwrap()));
                }

                // Everything else still comes from the scheme
                assert_eq!(colors.conflict, old.conflict);
                assert_eq!(colors.error, old.error);
                assert_eq!(colors.focus_highlight, old.focus_highlight);
                assert_eq!(colors.current_chunk_highlight, old.current_chunk_highlight);
                assert_eq!(colors.overscroll, old.overscroll);
                assert_eq!(colors.dimmed, old.dimmed);

                assert!(
                    colors
                        .inline
                        .approx_eq(Rgba::parse(expected.inline()).unwrap())
                );
            }
        }
    }
}

/// The colours each widget of a two-way comparison draws a chunk with.
/// Lines only in the left (old) file are a delete in the left pane, its
/// action gutter and the link map, and an insert in the right pane;
/// lines only in the right file the other way round.
struct ChunkViews {
    removed: [ChunkColors; 3],
    added: [ChunkColors; 3],
    changed: [ChunkColors; 3],
}

fn chunk_views(theme: &Theme, mode: DiffColorMode) -> ChunkViews {
    let left = theme.diff_colors(mode, Some(DiffSide::Old));
    let right = theme.diff_colors(mode, Some(DiffSide::New));
    let link = theme.link_diff_colors(mode, Some(DiffSide::Old));
    ChunkViews {
        removed: [left.delete, link.delete, right.insert],
        added: [left.insert, link.insert, right.delete],
        changed: [left.replace, link.replace, right.replace],
    }
}

const ALL_SCHEMES: [&str; 11] = [
    "meld-base",
    "meld-dark",
    "meld-lens-light",
    "meld-lens-dark",
    "meld-monokai",
    "meld-github-light",
    "meld-github-dark",
    "meld-jetbrains-islands-light",
    "meld-jetbrains-islands-dark",
    "classic",
    "solarized-dark",
];

#[test]
fn chunks_match_across_panes() {
    for id in ALL_SCHEMES
        .into_iter()
        .chain(STANDALONE_DARK_SCHEMES.map(|(id, ..)| id))
    {
        for dark in [false, true] {
            let theme = Theme::new(&manager(), id, dark);
            for mode in DiffColorMode::ALL {
                let views = chunk_views(&theme, mode);
                let by_side = mode.model() == ColorModel::BySide;
                for colors in [views.removed, views.added, views.changed] {
                    let same = colors.iter().all(|c| *c == colors[0]);
                    // Meld's by-side palettes colour each pane in one tone
                    // and only the link map by change
                    assert_eq!(same, !by_side, "{id} {mode:?}");
                }
                if !by_side && mode != DiffColorMode::Scheme {
                    let [removed, added, changed] =
                        [views.removed[0], views.added[0], views.changed[0]];
                    assert_ne!(removed, added, "{id} {mode:?}");
                    assert_ne!(removed, changed, "{id} {mode:?}");
                    assert_ne!(added, changed, "{id} {mode:?}");
                }
            }
        }
    }
}

#[test]
fn by_side_palettes_follow_meld() {
    // As meld/diffpalette.py: the old pane is all removed, the new pane
    // all added, and the link map is side-less.
    let theme = Theme::new(&manager(), "meld-lens-dark", true);
    for mode in [DiffColorMode::RedGreen, DiffColorMode::Colorblind] {
        let views = chunk_views(&theme, mode);
        let removed = get_diff_palette(mode, true, Some(DiffSide::Old))
            .unwrap()
            .replace;
        let added = get_diff_palette(mode, true, Some(DiffSide::New))
            .unwrap()
            .replace;
        let neutral = get_diff_palette(mode, true, None).unwrap();
        let fill = |c: ChunkColors| c.fill.to_hex();
        assert_eq!(fill(views.removed[0]), removed.fill);
        assert_eq!(fill(views.changed[0]), removed.fill);
        assert_eq!(fill(views.added[0]), removed.fill);
        assert_eq!(fill(views.removed[2]), added.fill);
        assert_eq!(fill(views.changed[2]), added.fill);
        assert_eq!(fill(views.added[2]), added.fill);
        assert_eq!(fill(views.removed[1]), neutral.delete.fill);
        assert_eq!(fill(views.added[1]), neutral.insert.fill);
        assert_eq!(fill(views.changed[1]), neutral.replace.fill);
    }
}

#[test]
fn link_map_swaps_when_left_pane_is_new() {
    let theme = theme("meld-lens-light");
    for mode in DiffColorMode::ALL {
        let old = theme.link_diff_colors(mode, Some(DiffSide::Old));
        assert_eq!(old, theme.diff_colors(mode, None));
        assert_eq!(theme.link_diff_colors(mode, None), old);
        let new = theme.link_diff_colors(mode, Some(DiffSide::New));
        assert_eq!(new.insert, old.delete, "{mode:?}");
        assert_eq!(new.delete, old.insert, "{mode:?}");
        assert_eq!(new.replace, old.replace, "{mode:?}");
        // With the left pane new, its deletes are added lines
        let left = theme.diff_colors(mode, Some(DiffSide::New));
        if mode.model() == ColorModel::ByChange {
            assert_eq!(new.delete, left.delete, "{mode:?}");
            assert_eq!(new.insert, left.insert, "{mode:?}");
        }
    }
}

#[test]
fn scheme_changes_use_delete_colours() {
    use StyleAttr::{Background as Bg, Foreground as Fg, LineBackground as Line};
    // Schemes with their own meld:delete chunk colours
    for id in bundled_scheme_ids() {
        let theme = Theme::from_scheme(&manager(), scheme(id));
        let old = theme.diff_colors(DiffColorMode::SchemeChanges, Some(DiffSide::Old));
        let new = theme.diff_colors(DiffColorMode::SchemeChanges, Some(DiffSide::New));
        let delete = ChunkColors {
            fill: theme.color("meld:delete", Bg),
            line: theme.color("meld:delete", Line),
        };
        let insert = theme.scheme_diff_colors().insert;
        assert_eq!(old.delete, delete, "{id}");
        assert_eq!(old.insert, insert, "{id}");
        assert_eq!(new.insert, delete, "{id}");
        assert_eq!(new.delete, insert, "{id}");
        assert_eq!(old.replace, theme.scheme_diff_colors().replace);
        assert_eq!(old.inline, theme.scheme_diff_colors().inline);
    }
    // Meld's base schemes only have a text colour for deletes; their
    // white background is no chunk colour
    for (id, dark) in [("meld-base", false), ("meld-dark", true)] {
        let theme = Theme::new(&manager(), id, dark);
        let removed = theme.diff_colors(DiffColorMode::SchemeChanges, None).delete;
        assert_eq!(removed.line, theme.color("meld:delete", Fg), "{id}");
        assert_ne!(removed.fill, Rgba::WHITE, "{id}");
        assert_eq!(removed.fill.is_dark(), dark, "{id}");
        assert!(
            removed.fill.r > removed.fill.g,
            "{id}: removed fill is reddish"
        );
    }
}

#[test]
fn opacity_scales_fills_more_than_outlines() {
    use meld_config::style::diff_color_alphas;
    assert_eq!(diff_color_alphas(100), (1.0, 1.0));
    assert_eq!(diff_color_alphas(50), (0.5, 0.75));
    // Clamped to the setting's range
    assert_eq!(diff_color_alphas(0), diff_color_alphas(10));
    assert_eq!(diff_color_alphas(-5), (0.1, 0.55));
    assert_eq!(diff_color_alphas(250), (1.0, 1.0));
    for percent in 10..=100 {
        let (fill, line) = diff_color_alphas(percent);
        assert!(line >= fill && line >= 0.55);
    }

    for id in ["meld-base", "meld-lens-dark"] {
        let theme = theme(id);
        for mode in DiffColorMode::ALL {
            for side in SIDES {
                let full = theme.diff_colors(mode, side);
                assert_eq!(full.with_opacity(100), full);
                let faint = full.with_opacity(40);
                for tag in [
                    ChunkTag::Insert,
                    ChunkTag::Delete,
                    ChunkTag::Replace,
                    ChunkTag::Conflict,
                    ChunkTag::Error,
                ] {
                    let (a, b) = (full.chunk(tag), faint.chunk(tag));
                    assert!((b.fill.a - a.fill.a * 0.4).abs() < 1e-6);
                    assert!((b.line.a - a.line.a * 0.7).abs() < 1e-6);
                    assert_eq!(b.fill.with_alpha(a.fill.a), a.fill);
                }
                assert!((faint.inline.a - full.inline.a * 0.4).abs() < 1e-6);
                // Highlights that aren't difference colours stay as they are
                assert_eq!(faint.current_chunk_highlight, full.current_chunk_highlight);
                assert_eq!(faint.current_line_highlight, full.current_line_highlight);
                assert_eq!(faint.overscroll, full.overscroll);
            }
        }
        // Both panes still match after scaling
        let mode = DiffColorMode::BlueOrange;
        let left = theme
            .diff_colors(mode, Some(DiffSide::Old))
            .with_opacity(30);
        let right = theme
            .diff_colors(mode, Some(DiffSide::New))
            .with_opacity(30);
        assert_eq!(left.replace, right.replace);
        assert_eq!(left.delete, right.insert);
    }
}

// set_base_style_scheme / adapt_style_scheme behaviour

#[test]
fn base_scheme_follows_darkness() {
    let manager = manager();
    let light = Theme::new(&manager, "meld-lens-light", false);
    assert_eq!(light.scheme().id(), "meld-lens-light");
    assert!(!light.is_dark());

    // Dark UI switches to the dark variant, with the dark base
    let dark = Theme::new(&manager, "meld-lens-light", true);
    assert_eq!(dark.scheme().id(), "meld-lens-dark");
    assert!(dark.is_dark());

    // The base schemes stand in for each other by darkness
    let base = Theme::new(&manager, "meld-dark", false);
    assert_eq!(base.scheme().id(), "meld-dark");

    // The default "classic" setting resolves
    let classic = Theme::new(&manager, "classic", false);
    assert_eq!(classic.scheme().id(), "classic");
    let classic_dark = Theme::new(&manager, "classic", true);
    assert_eq!(classic_dark.scheme().id(), "classic-dark");

    // Unknown schemes fall back to classic
    assert_eq!(
        Theme::new(&manager, "no-such-scheme", false).scheme().id(),
        "classic"
    );
}

#[test]
fn fallback_to_base_scheme_colours() {
    // A scheme without meld styles takes them from the base scheme
    let manager = manager();
    let theme = Theme::new(&manager, "classic", false);
    let base = scheme("meld-base");
    let expected = base.style("meld:insert").unwrap().background.unwrap();
    assert_eq!(theme.color("meld:insert", StyleAttr::Background), expected);
    assert_eq!(
        theme.lookup("meld:nonexistent", StyleAttr::Background),
        None
    );
    assert_eq!(
        theme.color("meld:nonexistent", StyleAttr::Background),
        Rgba::TRANSPARENT
    );

    let status = theme.status_colors();
    assert_eq!(status.new.to_hex(), "#008800");
    assert_eq!(status.removed.to_hex(), "#880000");
    assert_eq!(status.unknown.to_hex(), "#888888");
}

#[test]
fn theme_from_settings() {
    let mut settings = meld_config::Settings {
        style_scheme: "meld-lens-dark".into(),
        ..Default::default()
    };
    let manager = manager();
    assert_eq!(
        Theme::from_settings(&manager, &settings, false)
            .scheme()
            .id(),
        "meld-lens-light"
    );
    assert_eq!(
        Theme::from_settings(&manager, &settings, true)
            .scheme()
            .id(),
        "meld-lens-dark"
    );
    settings.style_variant = meld_config::StyleVariant::ForceDark;
    assert_eq!(
        Theme::from_settings(&manager, &settings, false)
            .scheme()
            .id(),
        "meld-lens-dark"
    );
}
