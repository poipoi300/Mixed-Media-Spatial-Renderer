use std::fs;

use serde_json::{json, Value};
use spatial_api::{
    CatalogSnapshot, MeterDisplayStyle, ThemeAxesSpec, ThemeColor, ThemeInkSpec, ThemeMeterSpec,
    ThemeSpec, ThemeSurfaceSpec,
};

use crate::{
    contrast::contrast_by_surface, Rgba, Theme, ThemeRegistry, UserThemeError, UserThemeFile,
    CLASSIC_PRESET_ID, DEFAULT_PRESET_ID,
};

#[test]
fn presets_are_complete_and_readable() {
    fn check_value(value: &Value, path: &str) {
        match value {
            Value::Object(fields) => fields
                .iter()
                .for_each(|(key, value)| check_value(value, &format!("{path}.{key}"))),
            Value::Array(values) if values.len() == 4 => {
                for channel in values {
                    assert!(
                        channel.as_f64().is_some_and(|v| (0.0..=1.0).contains(&v)),
                        "{path} contains an invalid channel: {channel}"
                    );
                }
            }
            Value::Array(values) => values
                .iter()
                .enumerate()
                .for_each(|(index, value)| check_value(value, &format!("{path}[{index}]"))),
            Value::Number(number) => {
                let value = number.as_f64().unwrap();
                assert!(value.is_finite() && value >= 0.0, "{path}: {value}");
            }
            Value::String(value) => assert!(!value.is_empty(), "{path} is empty"),
            value => panic!("{path} has unexpected value {value}"),
        }
    }

    assert_eq!(Theme::default().preset_id, DEFAULT_PRESET_ID);
    for id in ThemeRegistry::IDS {
        let theme = ThemeRegistry::get(id).unwrap();
        assert_eq!(theme.preset_id, id);
        check_value(&serde_json::to_value(&theme).unwrap(), id);
        for fraction in [
            theme.surface.chassis_alpha,
            theme.surface.translucent_alpha,
            theme.surface.grain_strength,
            theme.grille.opacity,
            theme.axes.neg_label_lift,
            theme.axes.neg_label_scale,
            theme.axes.neg_axis_scale,
        ] {
            assert!((0.0..=1.0).contains(&fraction), "{id}: {fraction}");
        }
        assert!(theme.grille.radius_px <= theme.grille.pitch_px / 2.0);
        assert!(theme.meter.matrix.dot_radius_px <= theme.meter.matrix.dot_pitch_px / 2.0);
        assert!((1..=8).contains(&theme.meter.matrix.dot_rows));
        assert_ne!(theme.meter.style, MeterDisplayStyle::Unknown);
        assert_readable(&theme);

        let resolved = ThemeRegistry::resolve(Some(id), Some(&ThemeSpec::default()));
        assert_eq!(resolved.theme, theme);
        assert!(resolved.warnings.is_empty());
    }
}

fn assert_readable(theme: &Theme) {
    for (surface, primary, muted) in contrast_by_surface(theme) {
        assert!(
            primary >= 4.5 && muted >= 3.0,
            "{} {surface}: primary {primary}, muted {muted}",
            theme.preset_id
        );
    }
}

#[test]
fn every_wire_token_merges_into_its_resolved_role() {
    let spec: ThemeSpec = serde_json::from_value(json!({
        "preset": "classic",
        "name": "Custom",
        "void": { "background_top": "#111", "background_bottom": "#121", "grid_line": "#1234", "orbital_arc": "#1245" },
        "surface": {
            "chassis_top": "#121", "chassis_bottom": "#123", "chassis_alpha": 0.8,
            "tray_top": "#222", "tray_bottom": "#223", "well_top": "#224", "well_bottom": "#225",
            "key_top": "#242", "key_bottom": "#243", "specular": "#2468", "border_subtle": "#2378",
            "grain_strength": 0.4, "perforation_strength": 0.2, "chamfer_px": 3.0,
            "chamfer_glow_start": "#fc1", "chamfer_glow_end": "#fc2",
            "corner_radius_px": 8.0, "control_radius_px": 9.0
        },
        "ink": { "primary": "#ffe", "secondary": "#ccc", "muted": "#cba", "inverse": "#222" },
        "hardware": { "accent": "#f01", "glow": "#f028", "cap_top": "#a02", "cap_bottom": "#802", "surface_tint": "#f03a", "led_off": "#401" },
        "search": { "accent": "#f61", "glow": "#f628", "cap_top": "#a62", "cap_bottom": "#862", "surface_tint": "#f63a", "led_off": "#461" },
        "meter": {
            "lit": "#8ac", "core": "#adf", "unlit": "#2348", "cursor": "#a01", "cursor_tip": "#b01",
            "segment_1": "#8bc", "segment_2": "#7ab", "segment_3": "#69a",
            "dot_pitch_px": 5.0, "dot_rows": 3, "style": "segmented"
        },
        "axes": { "x": "#f12", "y": "#1f2", "z": "#12f", "neg_label_lift": 0.4 },
        "status": { "live": "#c22", "warning": "#fc4", "error": "#f44", "ok": "#4f4" }
    }))
    .unwrap();
    let result = ThemeRegistry::resolve(Some(DEFAULT_PRESET_ID), Some(&spec));
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    let theme = result.theme;
    let base = ThemeRegistry::get(CLASSIC_PRESET_ID).unwrap();
    assert_eq!(theme.preset_id, CLASSIC_PRESET_ID);
    assert_eq!(theme.name, "Custom");

    let expected_colors = [
        (theme.void.background.top, "#111"),
        (theme.void.background.bottom, "#121"),
        (theme.void.grid_line, "#1234"),
        (theme.void.orbital_arc, "#1245"),
        (theme.surface.chassis.top, "#121"),
        (theme.surface.chassis.bottom, "#123"),
        (theme.surface.tray.top, "#222"),
        (theme.surface.tray.bottom, "#223"),
        (theme.surface.sunken.top, "#224"),
        (theme.surface.sunken.bottom, "#225"),
        (theme.surface.raised.top, "#242"),
        (theme.surface.raised.bottom, "#243"),
        (theme.border.specular, "#2468"),
        (theme.border.subtle, "#2378"),
        (theme.shape.chamfer_glow_start, "#fc1"),
        (theme.shape.chamfer_glow_end, "#fc2"),
        (theme.ink.primary, "#ffe"),
        (theme.ink.secondary, "#ccc"),
        (theme.ink.muted, "#cba"),
        (theme.ink.inverse, "#222"),
        (theme.hardware.domain.accent, "#f01"),
        (theme.hardware.domain.glow, "#f028"),
        (theme.hardware.domain.cap.top, "#a02"),
        (theme.hardware.domain.cap.bottom, "#802"),
        (theme.hardware.domain.surface_tint, "#f03a"),
        (theme.hardware.domain.led_off, "#401"),
        (theme.search.domain.accent, "#f61"),
        (theme.search.domain.glow, "#f628"),
        (theme.search.domain.cap.top, "#a62"),
        (theme.search.domain.cap.bottom, "#862"),
        (theme.search.domain.surface_tint, "#f63a"),
        (theme.search.domain.led_off, "#461"),
        (theme.meter.matrix.lit, "#8ac"),
        (theme.meter.matrix.core, "#adf"),
        (theme.meter.matrix.unlit, "#2348"),
        (theme.meter.cursor, "#a01"),
        (theme.meter.cursor_tip, "#b01"),
        (theme.meter.ramp[0], "#8bc"),
        (theme.meter.ramp[1], "#7ab"),
        (theme.meter.ramp[2], "#69a"),
        (theme.axes.colors[0], "#f12"),
        (theme.axes.colors[1], "#1f2"),
        (theme.axes.colors[2], "#12f"),
        (theme.status.live, "#c22"),
        (theme.status.warning, "#fc4"),
        (theme.status.error, "#f44"),
        (theme.status.ok, "#4f4"),
    ];
    for (color, hex) in expected_colors {
        assert_eq!(color, Rgba::from(ThemeColor::parse(hex).unwrap()), "{hex}");
    }
    assert_eq!(theme.surface.chassis_alpha, 0.8);
    assert_eq!(theme.surface.grain_strength, 0.4);
    assert_eq!(theme.grille.opacity, 0.2);
    assert_eq!(theme.shape.chamfer_px, 3.0);
    assert_eq!(theme.shape.corner_radius_px, 8.0);
    assert_eq!(theme.shape.control_radius_px, 9.0);
    assert_eq!(theme.meter.matrix.dot_pitch_px, 5.0);
    assert_eq!(theme.meter.matrix.dot_rows, 3);
    assert_eq!(theme.meter.style, MeterDisplayStyle::Segmented);
    assert_eq!(theme.axes.neg_label_lift, 0.4);
    assert_eq!(theme.axes.labels, theme.axes.colors);
    assert_eq!(theme.section.dirty, theme.status.warning);
    assert_eq!(theme.section.applied, theme.status.ok);
    assert_eq!(theme.section.error, theme.status.error);
    assert_eq!(theme.ink.disabled, base.ink.disabled);
    assert_eq!(theme.status.info, base.status.info);
    assert_eq!(theme.typography, base.typography);
}

#[test]
fn partial_and_invalid_overrides_keep_preset_siblings() {
    let fallback = ThemeRegistry::get(CLASSIC_PRESET_ID).unwrap();
    let spec = ThemeSpec {
        preset: Some("unknown_preset".into()),
        name: Some("   ".into()),
        surface: Some(ThemeSurfaceSpec {
            chassis_alpha: Some(2.0),
            grain_strength: Some(f32::NAN),
            corner_radius_px: Some(f32::INFINITY),
            chamfer_px: Some(-5.0),
            control_radius_px: Some(7.0),
            ..Default::default()
        }),
        meter: Some(ThemeMeterSpec {
            dot_pitch_px: Some(0.0),
            dot_rows: Some(9),
            style: Some(MeterDisplayStyle::Unknown),
            ..Default::default()
        }),
        axes: Some(ThemeAxesSpec {
            neg_label_lift: Some(-0.2),
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = ThemeRegistry::resolve(Some(CLASSIC_PRESET_ID), Some(&spec));
    let mut expected = fallback;
    expected.shape.control_radius_px = 7.0;
    assert_eq!(result.theme, expected);
    assert_eq!(result.warnings.len(), 10, "{:?}", result.warnings);
}

#[test]
fn invalid_server_values_fall_back_after_snapshot_decode() {
    let snapshot: CatalogSnapshot = serde_json::from_value(json!({
        "panel": {"theme": {
            "surface": {"chassis_alpha": 1.8, "control_radius_px": 100, "chamfer_px": -1},
            "meter": {"dot_pitch_px": 49, "dot_rows": 10, "lit": "#bcd", "core": "invalid"},
            "axes": true
        }},
        "projection": {"offset": 0, "limit": 10, "total": 0, "points": []}
    }))
    .unwrap();
    let spec = snapshot.panel.theme.unwrap();
    let mut expected = Theme::default();
    expected.meter.matrix.lit = Rgba::hex(0xbbccdd);
    assert_eq!(ThemeRegistry::resolve(None, Some(&spec)).theme, expected);
}

#[test]
fn contrast_guard_restores_transparent_ink_and_offending_surface_only() {
    let preset = Theme::default();
    let spec = ThemeSpec {
        ink: Some(ThemeInkSpec {
            primary: Some(ThemeColor::rgba(255, 255, 255, 12)),
            muted: Some(ThemeColor::rgb(0, 0, 0)),
            secondary: Some(ThemeColor::rgb(204, 204, 204)),
            ..Default::default()
        }),
        surface: Some(ThemeSurfaceSpec {
            tray_top: Some(ThemeColor::rgb(255, 255, 255)),
            tray_bottom: Some(ThemeColor::rgb(12, 13, 14)),
            control_radius_px: Some(7.0),
            ..Default::default()
        }),
        ..Default::default()
    };

    let result = ThemeRegistry::resolve(None, Some(&spec));
    // A white surface also conflicts with the secondary override on the
    // gradient, even though that ink is readable on the remaining surfaces.
    assert_eq!(result.theme.ink, preset.ink);
    assert_eq!(result.theme.surface.tray.top, preset.surface.tray.top);
    assert_eq!(result.theme.surface.tray.bottom, Rgba::hex(0x0c0d0e));
    assert_eq!(result.theme.shape.control_radius_px, 7.0);
    for field in ["ink.primary", "ink.muted", "surface.tray_top"] {
        assert!(result
            .warnings
            .iter()
            .any(|warning| warning.contains(field)));
    }
    assert_readable(&result.theme);
}

#[test]
fn contrast_guard_evaluates_alpha_against_the_backdrop() {
    let preset = Theme::default();
    let spec = ThemeSpec {
        surface: Some(ThemeSurfaceSpec {
            tray_top: Some(ThemeColor::rgba(255, 255, 255, 5)),
            ..Default::default()
        }),
        ..Default::default()
    };
    let result = ThemeRegistry::resolve(None, Some(&spec));
    assert_eq!(
        result.theme.surface.tray.top,
        Rgba::hex(0xffffff).with_alpha(5.0 / 255.0)
    );
    assert_eq!(result.theme.ink, preset.ink);
    assert!(result.warnings.is_empty());
    assert_readable(&result.theme);
}

#[test]
fn user_json_round_trips_and_loads_from_caller_path() {
    let spec = UserThemeFile {
        base: Some(CLASSIC_PRESET_ID.into()),
        overrides: ThemeSpec {
            preset: Some(DEFAULT_PRESET_ID.into()),
            name: Some("My Theme".into()),
            ink: Some(ThemeInkSpec {
                primary: Some(ThemeColor::rgb(223, 232, 240)),
                ..Default::default()
            }),
            ..Default::default()
        },
    };
    let file = tempfile::NamedTempFile::new().unwrap();
    let json = serde_json::to_vec(&spec).unwrap();
    fs::write(file.path(), &json).unwrap();
    let decoded: UserThemeFile = serde_json::from_slice(&json).unwrap();
    assert_eq!(decoded, spec);
    assert!(serde_json::to_value(&spec).unwrap().get("ink").is_some());
    let resolved = UserThemeFile::load(file.path(), None).unwrap();
    assert_eq!(resolved.theme.preset_id, CLASSIC_PRESET_ID);
    assert_eq!(resolved.theme.name, "My Theme");
    assert_eq!(resolved.theme.ink.primary, Rgba::hex(0xdfe8f0));
    assert!(resolved.warnings.is_empty());

    fs::write(file.path(), b"[]").unwrap();
    assert!(matches!(
        UserThemeFile::load(file.path(), None),
        Err(UserThemeError::Parse(_))
    ));
}

#[test]
fn classic_matches_current_hud_and_gizmo_colors() {
    let theme = ThemeRegistry::get(CLASSIC_PRESET_ID).unwrap();

    // spatial_viewer/src/main.rs: scene clear color.
    assert_eq!(theme.void.background.top, Rgba::rgb(0.025, 0.027, 0.032));

    // spatial_viewer_ui/src/lib.rs: pill background, buttons, and perf bars.
    assert_eq!(theme.surface.chassis.top, Rgba::rgb(0.03, 0.035, 0.045));
    assert_eq!(theme.surface.chassis_alpha, 0.86);
    assert_eq!(theme.surface.raised.bottom, Rgba::rgb(0.11, 0.13, 0.17));
    assert_eq!(theme.surface.raised.top, Rgba::rgb(0.18, 0.20, 0.25));
    assert_eq!(theme.hardware.pressed, Rgba::rgb(0.12, 0.40, 0.34));
    assert_eq!(theme.meter.matrix.lit, Rgba::new(0.32, 0.74, 0.93, 0.82));

    // spatial_viewer_ui/src/control_panel.rs: dropdown, labels, and fields.
    assert_eq!(theme.surface.tray.top, Rgba::new(0.045, 0.052, 0.068, 0.94));
    assert_eq!(theme.surface.sunken.top, Rgba::new(0.06, 0.07, 0.09, 0.95));
    assert_eq!(theme.ink.primary, Rgba::rgb(0.94, 0.96, 0.98));
    assert_eq!(theme.ink.secondary, Rgba::rgb(0.86, 0.90, 0.96));

    // spatial_viewer_ui/src/context_menu.rs: heading, disabled ink and border.
    assert_eq!(theme.ink.muted, Rgba::new(0.62, 0.68, 0.76, 0.90));
    assert_eq!(theme.ink.disabled, Rgba::new(0.60, 0.64, 0.70, 0.55));
    assert_eq!(theme.border.specular, Rgba::new(0.78, 0.84, 0.92, 0.60));

    // spatial_viewer_ui/src/text_entry.rs, controls_sheet.rs, and selection_box.rs.
    assert_eq!(theme.focus.ring, Rgba::rgb(0.22, 0.68, 1.0));
    assert_eq!(theme.search.highlight, Rgba::rgb(0.98, 0.86, 0.46));
    assert_eq!(theme.search.domain.accent, Rgba::new(1.0, 0.86, 0.24, 0.85));
    assert_eq!(
        theme.search.domain.surface_tint,
        Rgba::new(1.0, 0.86, 0.24, 0.10)
    );

    // spatial_viewer_ui/src/notices.rs and controls_sheet.rs.
    assert_eq!(theme.status.warning, Rgba::new(0.95, 0.70, 0.30, 0.75));
    assert_eq!(theme.status.error, Rgba::rgb(1.0, 0.50, 0.45));

    // spatial_viewer/src/axis_gizmo.rs: axis_color and AXIS_TEXT_COLORS.
    let [x, y, z] = theme.axes.colors;
    assert_eq!(x, Rgba::rgb(0.95, 0.18, 0.24));
    assert_eq!(y, Rgba::rgb(0.20, 0.92, 0.36));
    assert_eq!(z, Rgba::rgb(0.20, 0.48, 1.0));
    assert_eq!(
        theme.axes.labels,
        [
            Rgba::hex(0xff848e),
            Rgba::hex(0x84f29c),
            Rgba::hex(0x8ab2ff)
        ]
    );
    assert_eq!(theme.axes.neg_axis_scale, 0.72);
    assert_eq!(theme.axes.neg_label_scale, 0.90);
}
