use std::path::PathBuf;

use serde::Deserialize;

use super::parse::migrate_legacy_resize_bindings;
use super::*;
use crate::actor::reactor;
use crate::actor::wm_controller::WmCommand;
use crate::common::collections::HashMap;
use crate::layout_engine::{LayoutCommand, ResizeOrientation};

#[test]
fn overview_shortcuts_validate_within_their_own_scope() {
    use OverviewCommand::*;
    let defaults = Config::parse("[settings]\n[keys]").unwrap();
    let settings = &defaults.settings.ui.mission_control;
    assert!(settings.keys.is_none());
    assert_eq!(settings.keymap().get("Meta + Equal"), Some(&ZoomIn));
    assert_eq!(settings.keymap().get("Shift + F"), Some(&FitAllWorkspaces));

    let section = "[keys]\n[settings.ui.mission_control.keys]\n";
    for (bindings, expected) in [
        (r#""F" = "unknown""#, "unknown variant"),
        (r#""F + G" = "zoom_in""#, "Could not parse Overview shortcut"),
        (r#""Alt ++ F" = "zoom_in""#, "Could not parse Overview shortcut"),
        (
            "\"Alt + F\" = \"fit_workspace\"\n\"AltLeft + F\" = \"fit_workspace\"",
            "conflicts with another Overview binding",
        ),
    ] {
        let error = Config::parse(&format!("{section}{bindings}")).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    assert!(Config::parse(
        "[keys]\nF = \"show_mission_control_all\"\n[settings.ui.mission_control.keys]\nF = \"fit_workspace\""
    ).is_ok());
}

#[test]
fn overview_shortcut_edits_persist_and_keep_an_explicit_empty_map() {
    use OverviewCommand::*;
    let mut document =
        ConfigDocument::parse("[settings.ui.mission_control]\nenabled = true\n[keys]\n").unwrap();
    let edit = |document: &mut ConfigDocument, action, old, new: Option<&str>| {
        let change = document.edited(|s| {
            s.edit_overview_shortcut(action, old, new.map(str::to_owned))
                .map_err(anyhow::Error::msg)
        })?;
        *document = change.document;
        Ok::<_, anyhow::Error>(())
    };

    edit(&mut document, FitWorkspace, None, Some("Alt + G")).unwrap();
    edit(&mut document, FitWorkspace, Some("F"), Some("H")).unwrap();
    let before = document.to_string();
    assert!(edit(&mut document, FitWorkspace, Some("H"), Some("AltLeft + G")).is_err());
    assert_eq!(document.to_string(), before);
    let settings = document.source().unwrap().settings.ui.mission_control;
    assert_eq!(settings.keymap().get("Alt + G"), Some(&FitWorkspace));
    assert_eq!(settings.keymap().get("H"), Some(&FitWorkspace));
    assert_eq!(settings.keymap().get("F"), None);
    assert_eq!(settings.keymap().get("Shift + F"), Some(&FitAllWorkspaces));
    for (key, action) in settings.keymap() {
        edit(&mut document, *action, Some(key), None).unwrap();
    }

    let reloaded = ConfigDocument::parse(&document.to_string()).unwrap();
    assert_eq!(
        reloaded.source().unwrap().settings.ui.mission_control.keys,
        Some(Default::default())
    );
    assert!(reloaded.runtime().unwrap().settings.ui.mission_control.keymap().is_empty());
}

#[test]
fn scrolling_display_widths_merge_and_validate() {
    let settings: ScrollingLayoutSettings = toml::from_str(
        r#"
            column_width_ratio = 0.7
            min_column_width_ratio = 0.3
            max_column_width_ratio = 0.9
            [per_display."display-a"]
            column_width_ratio = 0.5
            "#,
    )
    .unwrap();
    assert_eq!(settings.preset_column_widths, vec![1.0 / 3.0, 0.5, 2.0 / 3.0]);
    assert_eq!(settings.widths_for_display(Some("display-a")), (0.5, 0.3, 0.9));
    assert_eq!(settings.widths_for_display(Some("other")), (0.7, 0.3, 0.9));
    assert_eq!(settings.widths_for_display(None), (0.7, 0.3, 0.9));
    assert!(settings.validate().is_empty());
    assert!(settings.effective_for_display(Some("display-a")).per_display.is_empty());

    let mut invalid = settings;
    invalid.per_display.get_mut("display-a").unwrap().max_column_width_ratio = Some(0.4);
    assert!(
        invalid
            .validate()
            .iter()
            .any(|issue| issue.contains("per_display[display-a].column_width_ratio"))
    );
}

#[test]
fn builtin_display_alias_falls_back_when_no_explicit_uuid_matches() {
    let settings: LayoutSettings = toml::from_str(
        r#"
            [gaps.per_display.builtin.outer]
            left = 2.0
            [gaps.per_display."explicit".outer]
            left = 12.0
            [scrolling]
            column_width_ratio = 0.7
            [scrolling.per_display.builtin]
            column_width_ratio = 0.85
            [scrolling.per_display."explicit"]
            column_width_ratio = 0.5
        "#,
    )
    .unwrap();
    assert_eq!(
        settings.gaps.effective_for_screen(Some("laptop"), true).outer.left,
        2.0
    );
    assert_eq!(
        settings.gaps.effective_for_screen(Some("ext"), false).outer.left,
        0.0
    );
    assert_eq!(
        settings.gaps.effective_for_screen(Some("explicit"), true).outer.left,
        12.0
    );
    assert_eq!(
        settings.scrolling.widths_for_screen(Some("laptop"), true).0,
        0.85
    );
    assert_eq!(settings.scrolling.widths_for_screen(Some("ext"), false).0, 0.7);
    assert_eq!(
        settings.scrolling.widths_for_screen(Some("explicit"), true).0,
        0.5
    );
}

#[test]
fn layout_insertion_point_supports_global_default_and_per_mode_override() {
    let settings: LayoutSettings = toml::from_str(
        r#"
                window_insertion_point = "end_of_tree"

                [traditional]
                window_insertion_point = "next_to_selection"
            "#,
    )
    .unwrap();

    assert_eq!(
        settings.window_insertion_point_for(LayoutMode::Traditional),
        WindowInsertionPoint::NextToSelection
    );
    assert_eq!(
        settings.window_insertion_point_for(LayoutMode::Bsp),
        WindowInsertionPoint::EndOfTree
    );
}

#[test]
fn app_rule_geometry_validation_rejects_invalid_values() {
    let mut settings = VirtualWorkspaceSettings::default();
    settings.app_rules.push(AppWorkspaceRule {
        app_id: Some("com.example.Tool".into()),
        floating: Some(false),
        position: Some(AppRulePosition { x: -0.1, y: 1.1 }),
        size: Some(AppRuleDimensions {
            w: Some(RuleDimension::Resize(RuleSizeValue::Points(0.0))),
            h: Some(RuleDimension::Resize(RuleSizeValue::Points(f64::NAN))),
        }),
        ..Default::default()
    });

    let issues = settings.validate();
    settings.app_rules[0].floating = None;
    assert!(settings.validate().iter().any(|issue| issue.contains("only applies")));
    assert!(issues.iter().any(|issue| issue.contains("between 0 and 1")));
    assert!(issues.iter().any(|issue| issue.contains("only applies")));
    assert!(issues.iter().any(|issue| issue.contains("finite positive")));
}

#[test]
fn app_rule_dimension_configuration_validates_and_round_trips() {
    let mut settings: VirtualWorkspaceSettings = toml::from_str(
        r#"
        app_rules = [
            { size = { w = " <= 50 ", h = 500 }, floating = true },
            { size = { w = "<50", h = ">=20" }, manage = false },
        ]
    "#,
    )
    .unwrap();
    let mut document = ConfigDocument::parse(
        "[settings]\n# Keep this setting\nanimate = false\n[keys]\n[virtual_workspaces]\n",
    )
    .unwrap();
    let rules = &settings.app_rules;
    document
        .update(|source| source.virtual_workspaces.app_rules.clone_from(rules))
        .unwrap();
    let saved = document.to_string();
    assert!(saved.contains("# Keep this setting\nanimate = false"));
    assert!(saved.contains("w = \"<=50\""));
    assert_eq!(
        Config::parse(&saved).unwrap().virtual_workspaces.app_rules,
        settings.app_rules
    );

    settings
        .app_rules
        .push(toml::from_str("size = { w = '<=50.0', h = 300 }").unwrap());
    assert!(
        settings
            .validate()
            .iter()
            .any(|issue| issue.contains("matches the same windows"))
    );

    for invalid in [
        "50", "<", "!=30", "==9", "< -2", ">0", ">=NaN", "<1e400", ">20pt",
    ] {
        let error = toml::from_str::<AppWorkspaceRule>(&format!("size = {{ h = '{invalid}' }}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("finite positive threshold"), "{error}");
    }
}

#[test]
fn app_rules_parse_is_resizable_optional_floating_and_percentage_sizes() {
    let settings: VirtualWorkspaceSettings = toml::from_str(
        r#"
        app_rules = [
            { is_resizable = false, floating = true, size = { w = "50%", h = 0.75 }, position = { x = 0.5, y = 0.5 } },
            { is_resizeable = true, app_id = "com.example.App", floating = false, size = { w = 0.57, h = 480 } },
            { app_id = "com.example.WorkspaceOnly", workspace = 1, size = { w = 1.0 } },
        ]
    "#,
    )
    .unwrap();
    assert!(settings.validate().is_empty(), "{:?}", settings.validate());

    let r = &settings.app_rules;
    assert_eq!((r[0].is_resizable, r[0].floating), (Some(false), Some(true)));
    assert_eq!((r[1].is_resizable, r[1].floating), (Some(true), Some(false)));
    assert_eq!(r[2].floating, None);
    use RuleSizeValue::{Percent, Points};
    for (rule, w, h) in [
        (&r[0], Percent(50.0), Some(Percent(75.0))),
        (&r[1], Percent(57.0), Some(Points(480.0))),
        (&r[2], Percent(100.0), None),
    ] {
        assert_eq!(rule.size.unwrap().resize(), Some(AppRuleSize { w: Some(w), h }));
    }

    let mut document = ConfigDocument::parse("[settings]\n[keys]\n[virtual_workspaces]\n").unwrap();
    document.update(|s| s.virtual_workspaces.app_rules.clone_from(r)).unwrap();
    let saved = document.to_string();
    assert!(
        saved.contains("w = \"50%\"")
            && saved.contains("h = \"75%\"")
            && saved.contains("w = \"57%\"")
    );
    assert_eq!(Config::parse(&saved).unwrap().virtual_workspaces.app_rules, *r);

    for invalid in ["0%", "-10%", "100.1%", "150%", "NaN%", "abc%"] {
        assert!(
            toml::from_str::<AppWorkspaceRule>(&format!("size = {{ w = '{invalid}' }}")).is_err()
        );
    }

    let distinct: VirtualWorkspaceSettings = toml::from_str(
        "app_rules = [{ is_resizable = false, floating = true }, { is_resizable = true, floating = false }]",
    ).unwrap();
    assert!(distinct.validate().is_empty());
}

#[test]
fn app_rule_validation_reports_invalid_regex_and_ignored_effects() {
    let mut settings = VirtualWorkspaceSettings::default();
    settings.app_rules.push(AppWorkspaceRule {
        app_id: Some("com.example.Tool".into()),
        workspace: Some(WorkspaceSelector::Index(1)),
        floating: Some(true),
        focus: true,
        manage: Some(false),
        title_regex: Some("[".into()),
        ..Default::default()
    });

    let issues = settings.validate();
    assert!(issues.iter().any(|issue| issue.contains("invalid title_regex")));
    assert!(!issues.iter().any(|issue| issue.contains("effects are ignored")));
    assert!(
        settings
            .warnings()
            .iter()
            .any(|warning| warning.contains("effects are ignored"))
    );
}

#[test]
fn resize_command_config_supports_legacy_and_oriented_forms() {
    #[derive(Deserialize)]
    struct TestConfig {
        keys: HashMap<String, WmCommand>,
    }

    let mut document: toml::Value = toml::from_str(
        r#"
            [keys]
            legacy = "resize_window_grow"
            sequence = ["resize_window_shrink", { resize_window_grow = "vertical" }]
            "#,
    )
    .unwrap();
    assert!(migrate_legacy_resize_bindings(&mut document));
    let config: TestConfig = document.try_into().unwrap();

    assert_eq!(
        config.keys["legacy"],
        WmCommand::ReactorCommand(reactor::Command::Layout(LayoutCommand::ResizeWindowGrow(
            ResizeOrientation::Horizontal
        )))
    );
    assert_eq!(
        config.keys["sequence"],
        WmCommand::Sequence(vec![
            WmCommand::ReactorCommand(reactor::Command::Layout(LayoutCommand::ResizeWindowShrink(
                ResizeOrientation::Horizontal
            ))),
            WmCommand::ReactorCommand(reactor::Command::Layout(LayoutCommand::ResizeWindowGrow(
                ResizeOrientation::Vertical
            ))),
        ])
    );
}

#[test]
fn highlighted_binding_mode_swaps_the_indicator_style() {
    use TextIndicatorStyle::{Badge, Plain};

    let mut s: MenuBarSettings = toml::from_str("").unwrap();
    assert_eq!(s.text_indicator("resize"), (Plain, "resize"));

    s = toml::from_str("binding_mode_style = \"highlight\"").unwrap();
    assert_eq!(s.text_indicator(""), (Plain, ""));
    assert_eq!(s.text_indicator("resize"), (Badge, ""));
    s.text_indicator_style = Badge;
    assert_eq!(s.text_indicator("resize"), (Plain, ""));
    s.show_binding_mode = false;
    assert_eq!(s.text_indicator("resize"), (Badge, ""));
}

#[test]
fn menu_bar_layout_folder_defaults_and_expands_home() {
    let settings: MenuBarSettings = toml::from_str("").unwrap();

    assert_eq!(settings.layout_folder, PathBuf::from("~/.config/rift/layouts"));
    assert_eq!(
        settings.resolved_layout_folder(),
        dirs::home_dir().unwrap().join(".config/rift/layouts")
    );
    let absolute: MenuBarSettings = toml::from_str("layout_folder = '/tmp/rift-layouts'").unwrap();
    assert_eq!(
        absolute.resolved_layout_folder(),
        PathBuf::from("/tmp/rift-layouts")
    );
}

#[test]
fn invalid_drop_zone_fraction_has_clear_validation_error() {
    let mut cfg = Config::default();
    cfg.settings.drag_drop.drop_zone_fraction = 0.09;
    assert!(
        cfg.validate()
            .iter()
            .any(|issue| issue.contains("drag_drop.drop_zone_fraction"))
    );
    cfg.settings.drag_drop.drop_zone_fraction = 0.46;
    assert!(
        cfg.validate()
            .iter()
            .any(|issue| issue.contains("drag_drop.drop_zone_fraction"))
    );
}

#[test]
fn custom_binding_modes_parse_and_expand_modifier_combinations() {
    let config = Config::parse(
        r#"
                [settings]
                [modifier_combinations]
                nav = "Alt + Shift"
                [keys]
                "Alt + R" = { binding_mode = "resize" }
                [binding_modes.resize]
                "nav + N" = { binding_mode = "default" }
            "#,
    )
    .unwrap();
    let keys_only = Config::parse("[settings]\n[keys]\nA = 'reload_config'").unwrap();
    assert_eq!(keys_only.binding_mode_specs.len(), 1);
    assert_eq!(keys_only.binding_mode_specs[0].0, "default");
    assert_eq!(config.binding_mode_specs[0].0, "default");
    assert_eq!(config.binding_mode_specs[1].0, "resize");
    assert!(config.binding_mode_specs[1]
            .1
            .iter()
            .any(|(spec, command)| spec == "Alt + Shift + N"
                && matches!(command, WmCommand::Wm(crate::actor::wm_controller::WmCmd::BindingMode(target)) if target == "default")));
}

#[test]
fn binding_mode_config_rejects_bad_targets_reserved_default_and_bad_hotkeys() {
    let missing = r#"
            [settings]
            [keys]
            "Alt + R" = { binding_mode = "does-not-exist" }
            [binding_modes.resize]
            "Escape" = { binding_mode = "default" }
        "#;
    assert!(Config::parse(&missing).unwrap_err().to_string().contains("does-not-exist"));

    let reserved = r#"
            [settings]
            [keys]
            [binding_modes.default]
        "#;
    assert!(Config::parse(&reserved).unwrap_err().to_string().contains("reserved"));

    let malformed = r#"
            [settings]
            [keys]
            "NotARealHotkey" = { binding_mode = "default" }
        "#;
    assert!(Config::parse(&malformed).unwrap_err().to_string().contains("hotkey"));
}

#[test]
fn command_arrays_parse_save_and_follow_keymap_renames() {
    use crate::actor::wm_controller::WmCmd;

    let text = r#"
            [settings]
            [keys]
            "Alt + 1" = [{ move_window_to_workspace = 0 }, { binding_mode = "move" }]
            [binding_modes.move]
            "1" = [{ move_window_to_workspace = 0 }, { binding_mode = "default" }]
        "#;
    let sequence = |mode: &str| {
        WmCommand::Sequence(vec![
            WmCommand::Wm(WmCmd::MoveWindowToWorkspace(WorkspaceSelector::Index(0))),
            WmCommand::Wm(WmCmd::BindingMode(mode.into())),
        ])
    };
    let config = Config::parse(text).unwrap();
    assert_eq!(config.binding_mode_specs[0].1, [(
        "Alt + 1".to_string(),
        sequence("move")
    )]);
    assert_eq!(config.binding_mode_specs[1].1, [(
        "1".to_string(),
        sequence("default")
    )]);

    let missing = text.replace("\"default\" }]", "\"missing\" }]");
    assert!(Config::parse(&missing).unwrap_err().to_string().contains("missing"));
    for empty in ["[]", "[[]]"] {
        let config = format!("[settings]\n[keys]\n\"A\" = {empty}");
        assert!(Config::parse(&config).unwrap_err().to_string().contains("empty"));
    }

    let mut document = ConfigDocument::parse(text).unwrap();
    document
        .update(|source| source.rename_keymap("move", "go".into()).unwrap())
        .unwrap();
    let saved = document.to_string();
    assert!(
        saved
            .contains(r#""Alt + 1" = [{ move_window_to_workspace = 0 }, { binding_mode = "go" }]"#),
        "{saved}"
    );
    let source = document.source().unwrap();
    assert_eq!(source.keys["Alt + 1"], sequence("go"));
    assert_eq!(source.binding_modes["go"]["1"], sequence("default"));
}

#[test]
fn config_validation_rejects_duplicate_binding_mode_names() {
    let mut json = serde_json::to_value(Config::default()).unwrap();
    json["binding_mode_specs"] = serde_json::json!([["default", []], ["default", []]]);
    let config: Config = serde_json::from_value(json.clone()).unwrap();
    assert!(config.validate().iter().any(|issue| issue.contains("unique")));
    json["binding_mode_specs"] = serde_json::json!([["default", [["A", []]]]]);
    let config: Config = serde_json::from_value(json).unwrap();
    assert!(config.validate().iter().any(|issue| issue.contains("empty")));
}

#[test]
fn scalar_edit_preserves_all_other_source_bytes_and_rolls_back_invalid_edits() {
    let original = include_str!("../../../rift.default.toml")
        .replace(
            "animation_duration = 0.18",
            "animation_duration = 0.18 # my timing",
        )
        .replace(
            "# [settings.ui.menu_bar.workspace_symbols]",
            "[settings.ui.menu_bar.workspace_symbols]\n'Code.Review' = 'eye'",
        )
        .replace("\n[keys]\n", "\n# custom key documentation\n[keys]\n");
    let mut document = ConfigDocument::parse(&original).unwrap();
    document.update(|_| {}).unwrap();
    assert_eq!(document.to_string(), original);
    let runtime = document.update(|source| source.settings.animation_duration = 0.2).unwrap();
    assert_eq!(runtime.settings.animation_duration, 0.2);
    assert_eq!(
        document.to_string(),
        original.replace("animation_duration = 0.18", "animation_duration = 0.2")
    );
    let saved = document.to_string();
    assert!(document.update(|source| source.settings.animation_duration = -1.0).is_err());
    assert_eq!(document.to_string(), saved);
    let invalid = saved.replace("animation_duration = 0.2", "animation_duration = -1.0");
    let error = ConfigDocument::load(&invalid).err().expect("invalid timing must fail on load");
    assert!(error.to_string().contains("animation_duration"));
}

#[test]
fn typed_collection_insertions_round_trip() {
    let mut document = ConfigDocument::default();
    document
        .update(|source| {
            source.virtual_workspaces.workspace_names = vec!["coding".into(), "mail".into()];
            source.settings.layout.gaps.per_display.insert("display-a".into(), GapOverride {
                inner: Some(InnerGaps { horizontal: 8.0, vertical: 8.0 }),
                outer: None,
            });
            source.virtual_workspaces.app_rules.push(AppWorkspaceRule {
                app_id: Some("com.example.Tool".into()),
                floating: Some(true),
                position: Some(AppRulePosition { x: 0.4, y: 0.7 }),
                ..Default::default()
            });
            source.virtual_workspaces.workspace_rules.push(WorkspaceLayoutRule {
                workspace: WorkspaceSelector::Index(1),
                layout: Some(LayoutMode::Scrolling),
                display: None,
            });
        })
        .unwrap();
    let runtime = Config::parse(&document.to_string()).unwrap();
    assert_eq!(runtime.virtual_workspaces.workspace_names, ["coding", "mail"]);
    assert_eq!(runtime.virtual_workspaces.app_rules.len(), 1);
    assert_eq!(runtime.virtual_workspaces.workspace_rules.len(), 1);
    assert!(runtime.settings.layout.gaps.per_display.contains_key("display-a"));
}

#[test]
fn key_edits_preserve_source_aliases_and_inline_commands() {
    let mut document = ConfigDocument::default();
    document
        .update(|source| {
            source.keys.insert("comb1 + Q".into(), source.keys["Alt + H"].clone());
        })
        .unwrap();
    let text = document.to_string();
    assert!(
        text.contains("\"comb1 + Q\" = { move_focus = \"left\" }"),
        "{text}"
    );
    assert!(text.contains("\"Alt + H\" = { move_focus = \"left\" }"));
    let runtime = Config::parse(&text).unwrap();
    assert!(runtime.binding_mode_specs[0].1.iter().any(|(key, _)| key == "Alt + Shift + Q"));
    document
        .update(|source| {
            source.keys.remove("comb1 + Q");
        })
        .unwrap();
    assert!(!document.to_string().contains("\"comb1 + Q\" ="));
}

#[test]
fn document_save_preserves_symlink_and_reloadable_source() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("nested/config.toml");
    let mut document = ConfigDocument::default();
    document.save(&target).unwrap();
    let link = dir.path().join("config.toml");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    document.update(|source| source.settings.animate = true).unwrap();
    document.save(&link).unwrap();
    assert!(link.is_symlink());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), document.to_string());
    assert!(Config::read(&link).unwrap().settings.animate);
}

#[test]
fn commented_optional_setting_uses_example_anchor_and_resets_to_omission() {
    let mut document = ConfigDocument::default();
    document.update(|source| source.settings.default_disable = false).unwrap();
    let text = document.to_string();
    assert!(text.contains("#default_disable = false\ndefault_disable = false\n"));
    assert!(
        text.find("default_disable = false\n").unwrap()
            < text.find("focus_follows_mouse = true").unwrap()
    );
    document.update(|source| source.settings.default_disable = true).unwrap();
    assert_eq!(document.to_string(), include_str!("../../../rift.default.toml"));
}

#[test]
fn serde_without_binding_mode_specs_reconstructs_from_keys() {
    let cfg = Config::default();
    let mut json = serde_json::to_value(&cfg).unwrap();
    json.as_object_mut().unwrap().remove("binding_mode_specs");

    let round_tripped: Config = serde_json::from_value(json).unwrap();

    assert_eq!(
        round_tripped.binding_mode_specs[0].1.len(),
        round_tripped.keys.len()
    );
    assert!(!round_tripped.binding_mode_specs[0].1.is_empty());
}

#[test]
fn workspace_resize_cleans_removed_assignments_and_preserves_valid_rules() {
    let mut settings = VirtualWorkspaceSettings::default();
    settings.workspace_names = vec!["one".into(), "two".into(), "three".into()];
    settings.default_workspace = 2;
    settings.workspace_rules = vec![
        WorkspaceLayoutRule {
            workspace: WorkspaceSelector::Name("three".into()),
            layout: Some(LayoutMode::Stack),
            display: None,
        },
        WorkspaceLayoutRule {
            workspace: WorkspaceSelector::Index(0),
            layout: Some(LayoutMode::Bsp),
            display: None,
        },
    ];
    settings.app_rules = vec![AppWorkspaceRule {
        workspace: Some(WorkspaceSelector::Index(2)),
        ..Default::default()
    }];
    settings.resize(2);
    assert_eq!(settings.workspace_names, ["one", "two"]);
    assert_eq!(settings.default_workspace, 1);
    assert_eq!(settings.workspace_rules.len(), 1);
    assert_eq!(
        settings.workspace_rules[0].workspace,
        WorkspaceSelector::Index(0)
    );
    assert_eq!(settings.app_rules[0].workspace, None);
    settings.resize(MAX_WORKSPACES + 1);
    assert_eq!(settings.workspace_names, ["one", "two"]);
    assert!(!settings.validate().is_empty());
}

#[test]
fn keymap_rename_and_delete_update_both_command_encodings_and_self_references() {
    use rift_protocol::ReactorCommand;

    use crate::actor::wm_controller::WmCmd;
    let mut source = ConfigSource {
        settings: Config::default().settings,
        keys: Default::default(),
        binding_modes: Default::default(),
        virtual_workspaces: Default::default(),
        modifier_combinations: Default::default(),
    };
    source.create_keymap("edit".into()).unwrap();
    source.keys.insert("A".into(), WmCommand::Wm(WmCmd::BindingMode("edit".into())));
    source.keymap_mut("edit").unwrap().insert(
        "B".into(),
        WmCommand::ReactorCommand(reactor::Command::Reactor(ReactorCommand::BindingMode(
            "edit".into(),
        ))),
    );
    source.rename_keymap("edit", "renamed".into()).unwrap();
    assert!(source.keymap("edit").is_none());
    assert!(
        matches!(source.keys.get("A"), Some(WmCommand::Wm(WmCmd::BindingMode(name))) if name == "renamed")
    );
    assert!(
        matches!(source.keymap("renamed").unwrap().get("B"), Some(WmCommand::ReactorCommand(reactor::Command::Reactor(ReactorCommand::BindingMode(name)))) if name == "renamed")
    );
    source.keys.insert("C".into(), source.keymap("renamed").unwrap()["B"].clone());
    source.delete_keymap("renamed").unwrap();
    assert!(source.keymap("renamed").is_none());
    assert!(
        matches!(source.keys.get("A"), Some(WmCommand::Wm(WmCmd::BindingMode(name))) if name == "default")
    );
    assert!(
        matches!(source.keys.get("C"), Some(WmCommand::ReactorCommand(reactor::Command::Reactor(ReactorCommand::BindingMode(name)))) if name == "default")
    );
}

#[test]
fn main_stack_line_configs_keep_their_meaning() {
    let defaults = Config::parse("[keys]\n[settings]").unwrap().settings.ui.stack_line;
    assert!(defaults.enabled);
    assert_eq!(defaults.reserve().total(), 28.0);
    for enabled in [false, true] {
        let text = format!(
            "[keys]\n[settings.ui.stack_line]\nenabled = {enabled}\nthickness = 4\nspacing = 1.0"
        );
        let tabs = Config::parse(&text).unwrap().settings.ui.stack_line;
        assert_eq!(tabs.enabled, enabled);
        assert_eq!(tabs.thickness, 20.0);
        assert_eq!(tabs.reserve().total(), if enabled { 21.0 } else { 0.0 });
    }
}

#[test]
fn stack_tab_geometry_rejects_unusable_values() {
    for text in [
        "thickness = 19.5",
        "thickness = nan",
        "spacing = -1.0",
        "spacing = inf",
    ] {
        let tabs: StackLineSettings = toml::from_str(text).unwrap();
        assert_eq!(tabs.validate().len(), 1, "{text}");
    }
}

#[test]
fn ordered_display_preferences_round_trip_and_validate() {
    let mut document = ConfigDocument::default();
    for display in [r#""builtin""#, r#"["builtin", "right"]"#] {
        let rule: WorkspaceLayoutRule =
            toml::from_str(&format!("workspace = 0\ndisplay = {display}")).unwrap();
        let expected: toml::Table = toml::from_str(&format!("display = {display}")).unwrap();
        assert_eq!(
            toml::Value::try_from(&rule).unwrap()["display"],
            expected["display"]
        );
        document
            .update(|s| s.virtual_workspaces.workspace_rules = vec![rule.clone()])
            .unwrap();
        assert_eq!(document.runtime().unwrap().virtual_workspaces.workspace_rules, [
            rule
        ]);
    }
    for values in [vec![], vec![""], vec!["builtin", " "]] {
        let error = document
            .update(|s| {
                s.virtual_workspaces.workspace_rules[0].display =
                    Some(values.into_iter().map(String::from).collect());
            })
            .unwrap_err();
        assert!(error.to_string().contains("Workspace rule 0 display preferences"));
    }
}

#[test]
fn workspace_names_reject_explicit_and_generated_collisions() {
    for names in [vec!["Main", "Dev", "Main"], vec!["Workspace 3"], vec![
        "",
        "Workspace 1",
    ]] {
        let settings = VirtualWorkspaceSettings {
            default_workspace_count: 3,
            workspace_names: names.into_iter().map(String::from).collect(),
            ..Default::default()
        };
        assert!(
            settings
                .validate()
                .iter()
                .any(|issue| issue.contains("Duplicate workspace name"))
        );
    }
}

#[test]
fn app_rule_commas_stay_on_the_preceding_line() {
    let mut document = ConfigDocument::parse(
        r#"[settings]
[keys]
[virtual_workspaces]
app_rules = [
  { app_id = "com.example.a", workspace = 1 },
  { app_id = "com.example.b", workspace = 1 },
  { app_id = "com.example.c", workspace = 1 }
]
"#,
    )
    .unwrap();
    let check = |document: &ConfigDocument, expected: usize| {
        let text = document.to_string();
        assert!(
            !text.lines().any(|line| line.trim_start().starts_with(',')),
            "{text}"
        );
        let start = text.rfind("\napp_rules = [").unwrap();
        let end = start + text[start..].find("\n]").unwrap();
        assert!(!text[start..end].contains("\n\n"), "{text}");
        assert_eq!(
            Config::parse(&text).unwrap().virtual_workspaces.app_rules.len(),
            expected
        );
    };
    document
        .update(|source| {
            source.virtual_workspaces.app_rules.push(AppWorkspaceRule {
                app_id: Some("com.example.d".into()),
                ..Default::default()
            })
        })
        .unwrap();
    check(&document, 4);
    document
        .update(|source| source.virtual_workspaces.app_rules[1].floating = Some(true))
        .unwrap();
    check(&document, 4);
    document
        .update(|source| drop(source.virtual_workspaces.app_rules.remove(0)))
        .unwrap();
    check(&document, 3);
    document
        .update(|source| drop(source.virtual_workspaces.app_rules.pop()))
        .unwrap();
    check(&document, 2);
}

#[test]
fn binding_edits_never_overwrite_overlapping_shortcuts() {
    let mut source = ConfigDocument::default().source().unwrap();
    let focus_left = source.keys["Alt + H"].clone();
    let toggle = source.keys["Alt + Z"].clone();
    // `comb1` expands to the same keys as an explicit binding.
    let combination = source.modifier_combinations["comb1"].clone();
    let (key, command) = source
        .conflicting_binding("default", &format!("{combination} + H"), None)
        .unwrap();
    assert_eq!((key.as_str(), command), ("comb1 + H", &source.keys["comb1 + H"]));
    // Left/right-specific modifiers overlap their family.
    assert!(source.conflicting_binding("default", "AltLeft + H", None).is_some());
    assert!(source.conflicting_binding("default", "Alt + H", Some("Alt + H")).is_none());

    let before = source.keys.clone();
    let taken = source.bind("default", None, "AltLeft + h".into(), toggle.clone());
    assert!(taken.unwrap_err().contains("Alt + H"));
    assert!(source.bind("default", None, "Alt + Nope".into(), toggle.clone()).is_err());
    // A rebinding whose original changed elsewhere fails instead of clobbering it.
    let stale = source.bind(
        "default",
        Some(("Alt + H", &toggle)),
        "Alt + B".into(),
        toggle.clone(),
    );
    assert!(stale.is_err());
    assert_eq!(source.keys, before);

    source
        .bind(
            "default",
            Some(("Alt + H", &focus_left)),
            "Alt + B".into(),
            focus_left.clone(),
        )
        .unwrap();
    assert!(!source.keys.contains_key("Alt + H"));
    assert_eq!(source.keys["Alt + B"], focus_left);
    // Keeping the key while changing parameters replaces the command in place.
    source
        .bind(
            "default",
            Some(("Alt + B", &focus_left)),
            "Alt + B".into(),
            toggle.clone(),
        )
        .unwrap();
    assert_eq!(source.keys["Alt + B"], toggle);
}

#[test]
fn rebinding_preserves_unrelated_source_lines() {
    let document = ConfigDocument::default();
    let source = document.source().unwrap();
    let focus_left = source.keys["Alt + H"].clone();
    let text = document.to_string();
    let edited = document
        .edited_from(source, |s| {
            s.bind(
                "default",
                Some(("Alt + H", &focus_left)),
                "Alt + B".into(),
                focus_left.clone(),
            )
            .map_err(anyhow::Error::msg)
        })
        .unwrap()
        .document
        .to_string();
    let removed: Vec<_> = text.lines().filter(|line| !edited.contains(line)).collect();
    assert_eq!(removed, [r#""Alt + H" = { move_focus = "left" }"#]);
}

#[test]
fn replacing_shortcuts_is_atomic_and_scoped_to_the_reviewed_mode() {
    use std::collections::BTreeMap;
    let document = ConfigDocument::default();
    let defaults = document.source().unwrap();
    let first = defaults.keys["Alt + H"].clone();
    let second = defaults.keys["Alt + L"].clone();
    let replacement = defaults.keys["Alt + Z"].clone();
    let mut source = defaults.clone();
    source.keys = BTreeMap::from([
        ("AltLeft + H".into(), first.clone()),
        ("AltRight + H".into(), second.clone()),
        ("Ctrl + Q".into(), first.clone()),
        ("Alt + K".into(), replacement.clone()),
    ]);
    source.binding_modes.insert(
        "edit".into(),
        BTreeMap::from([("Alt + H".into(), second.clone())]),
    );
    let reviewed = vec![
        ("AltLeft + H".into(), first.clone()),
        ("AltRight + H".into(), second.clone()),
    ];
    let replace =
        |source: &mut ConfigSource, old: &WmCommand, conflicts: &[(String, WmCommand)]| {
            source.bind_replacing(
                "default",
                Some(("Alt + K", old)),
                "Alt + H".into(),
                replacement.clone(),
                conflicts,
            )
        };
    let before = source.clone();
    assert!(replace(&mut source, &replacement, &reviewed[..1]).is_err());
    assert!(source == before);
    assert!(replace(&mut source, &first, &reviewed).is_err());
    assert!(source == before);
    source.keys.insert("AltRight + H".into(), first.clone());
    let changed = source.clone();
    assert!(replace(&mut source, &replacement, &reviewed).is_err());
    assert!(source == changed);
    source = before;
    replace(&mut source, &replacement, &reviewed).unwrap();
    assert_eq!(
        source.keys,
        BTreeMap::from([
            ("Alt + H".into(), replacement.clone()),
            ("Ctrl + Q".into(), first)
        ])
    );
    assert_eq!(source.binding_modes["edit"]["Alt + H"], second);
    // The successful transaction survives the actual TOML document and parser boundary.
    let edited = document
        .edited(|current| {
            *current = source.clone();
            Ok(())
        })
        .unwrap();
    let reopened = ConfigDocument::parse(&edited.document.to_string()).unwrap().source().unwrap();
    assert_eq!(reopened.keys, source.keys);
    assert_eq!(reopened.binding_modes, source.binding_modes);
}

#[test]
fn overview_swipe_defaults_and_validation() {
    let parse = |toml| toml::from_str::<MissionControlSettings>(toml).unwrap().gestures;
    let defaults = MissionControlGestureSettings::default();
    assert_eq!(parse(""), defaults);
    let enabled = MissionControlGestureSettings { enabled: true, ..defaults };
    assert_eq!(parse("[gestures]\nenabled = true"), enabled);
    let mut settings = Config::default().settings;
    for (fingers, distance_pct, commit_threshold, horizontal_tolerance, invalid) in [
        (0, f64::NAN, f64::INFINITY, -1., true),
        (1, 1., 0., 0., false),
        (1, 1., 1., 0., false),
    ] {
        settings.ui.mission_control.gestures = MissionControlGestureSettings {
            fingers,
            distance_pct,
            commit_threshold,
            horizontal_tolerance,
            ..defaults
        };
        let issues = settings.validate().join("\n");
        for field in "fingers distance_pct commit_threshold horizontal_tolerance".split(' ') {
            let prefix = format!("settings.ui.mission_control.gestures.{field} ");
            assert_eq!(issues.contains(&prefix), invalid, "{field}: {issues}");
        }
    }
}

#[test]
fn overview_zoom_and_window_layout_parse_validate_and_round_trip() {
    use OverviewInitialZoom::*;
    let parse = |text: &str| toml::from_str::<MissionControlSettings>(text);
    let defaults = parse("").unwrap();
    assert_eq!(defaults.initial_zoom, Zoom(0.34));
    assert_eq!(defaults.window_layout, OverviewWindowLayout::Actual);
    assert!(parse("window_layout = \"grid\"").is_err());
    for (value, expected) in [
        (
            "true",
            "a zoom factor, \"fit_workspace\", or \"fit_all_workspaces\"",
        ),
        ("\"fit_workspce\"", "Did you mean `fit_workspace`?"),
    ] {
        let source = format!("[keys]\n[settings.ui.mission_control]\ninitial_zoom = {value}");
        let error = Config::parse(&source).unwrap_err().to_string();
        assert!(
            error.contains(expected) && !error.contains("untagged"),
            "{error}"
        );
    }

    let mut document = ConfigDocument::default();
    for (value, zoom) in [
        ("0.65", Zoom(0.65)),
        ("1", Zoom(1.0)),
        ("\"fit_workspace\"", FitWorkspace),
        ("\"fit_all_workspaces\"", FitAllWorkspaces),
    ] {
        let text = format!("initial_zoom = {value}\nwindow_layout = \"spread\"");
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed.initial_zoom, zoom);
        assert_eq!(parsed.window_layout, OverviewWindowLayout::Spread);
        let expected = parsed.clone();
        let edit = document.edited(|source| {
            source.settings.ui.mission_control = parsed;
            Ok(())
        });
        document = edit.unwrap().document;
        let reopened = ConfigDocument::parse(&document.to_string()).unwrap().source().unwrap();
        assert_eq!(reopened.settings.ui.mission_control, expected);
    }

    let mut settings = Config::default().settings;
    let mut valid = |zoom| {
        settings.ui.mission_control.initial_zoom = Zoom(zoom);
        !settings.validate().join("\n").contains("mission_control.initial_zoom")
    };
    assert!([0.08, 0.65, 2.0].into_iter().all(&mut valid));
    assert!(![0.0, 0.05, 2.5, f64::NAN, f64::INFINITY].into_iter().any(valid));
}
