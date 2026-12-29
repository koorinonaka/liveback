use super::*;
use crate::test_support::TmpDir;

#[test]
fn audio_gain_clamps_percent_and_honors_mute() {
    for (percent, gain) in [(-1, 0.0), (0, 0.0), (50, 0.5), (100, 1.0), (101, 1.0)] {
        assert_eq!(audio_gain(percent, false), gain);
        assert_eq!(audio_gain(percent, true), 0.0);
    }
}

fn stored(json: &str) -> Map<String, Value> {
    match serde_json::from_str::<Value>(json).expect("test fixture must be valid JSON") {
        Value::Object(map) => map,
        other => panic!("test fixture must be an object, got {other}"),
    }
}

fn temp_path(name: &str) -> TmpDir {
    // The helper hands back a path that is ready to write to, so it makes the parent
    // directory here rather than leaving every caller to remember to do it first.
    TmpDir::new("livia-settings-tests").create().child(name)
}

/// The exact record the shipping app wrote, captured from
/// `%APPDATA%\com.liveback.desktop\settings.json`.
const REAL_FILE: &str = r#"{
  "settings": {
    "autoStart": false,
    "clipHotkey": "Ctrl+Shift+S",
    "clipSeconds": 30,
    "diagnosticsDrawerOpen": true,
    "frameRate": 60,
    "hotkey": "Ctrl+Shift+R",
    "includeCursor": true,
    "lastCaptureExecutable": "spike_d3d_window.exe",
    "muted": false,
    "retentionCapacityGb": 20,
    "retentionMinutes": 15,
    "sessionLifetimeDays": 30,
    "sessionViewMode": "list",
    "version": 2,
    "volumePercent": 100,
    "windowState": {
      "height": 1041,
      "width": 1936,
      "x": 0,
      "y": 0
    }
  }
}"#;

#[test]
fn reads_the_record_the_frontend_actually_wrote() {
    let path = temp_path("real.json");
    fs::write(&path, REAL_FILE).unwrap();
    let settings = load(&path);
    assert_eq!(settings.version, 2);
    assert_eq!(settings.retention_minutes, 15);
    assert_eq!(settings.frame_rate, 60);
    assert!(settings.include_cursor);
    assert!(settings.diagnostics_drawer_open);
    assert_eq!(settings.hotkey, "Ctrl+Shift+R");
    // `clipHotkey` / `clipSeconds` are still in REAL_FILE above and are
    // simply not read any more (task1090) -- which is the compatibility
    // claim: an old record loads without complaint.
    assert_eq!(settings.session_view_mode, SessionViewMode::List);
    assert_eq!(settings.volume_percent, 100);
    assert_eq!(settings.retention_capacity_gb, 20);
    assert_eq!(settings.session_lifetime_days, 30);
    assert_eq!(
        settings.last_capture_executable.as_deref(),
        Some("spike_d3d_window.exe")
    );
    // The record predates task2650's `maximized` key: it has to read back as
    // `false` rather than sinking the whole `windowState` (and with it every
    // setting) to defaults.
    assert_eq!(
        settings.window_state,
        Some(WindowState {
            height: 1041,
            maximized: false,
            width: 1936,
            x: 0,
            y: 0
        })
    );
    assert_eq!(settings.export_output_directory, None);
}

/// Byte-identical apart from the two keys task1090 retired: everything the
/// build still knows about survives a load/save untouched, and the dead keys
/// drop out on the way. `REAL_FILE` stays as the shipping record wrote it --
/// it is the thing being tested against, not a fixture to keep up to date.
#[test]
fn rewriting_an_unchanged_record_only_drops_the_retired_keys() {
    let path = temp_path("roundtrip-file.json");
    fs::write(&path, REAL_FILE).unwrap();
    let settings = load(&path);
    save(&path, &settings).unwrap();
    let expected = REAL_FILE
        .lines()
        .filter(|line| !line.contains("clipHotkey") && !line.contains("clipSeconds"))
        .collect::<Vec<_>>()
        .join(
            "
",
        );
    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
}

#[test]
fn absent_optional_fields_are_not_written_back_as_null() {
    let path = temp_path("no-optionals.json");
    save(&path, &AppSettings::default()).unwrap();
    let written = fs::read_to_string(&path).unwrap();
    assert!(!written.contains("exportOutputDirectory"), "{written}");
    assert!(!written.contains("lastCaptureExecutable"), "{written}");
    assert!(!written.contains("windowState"), "{written}");
}

#[test]
fn save_preserves_other_store_keys() {
    let path = temp_path("other-keys.json");
    fs::write(
        &path,
        r#"{"somethingElse":{"a":1},"settings":{"version":2}}"#,
    )
    .unwrap();
    save(&path, &AppSettings::default()).unwrap();
    let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(value["somethingElse"]["a"], 1);
}

/// t261025-ea25: `save` writes `settings.json.tmp` and renames it over the
/// file, so a crash mid-write never leaves a truncated `settings.json`. A crash
/// between the two steps leaves the sibling behind; the next save has to take
/// it over, not pile another one next to it.
#[test]
fn save_renames_over_the_file_and_leaves_no_temp_behind() {
    let dir = std::env::temp_dir()
        .join("livia-settings-tests")
        .join("atomic-save");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.json");
    fs::write(dir.join("settings.json.tmp"), "{ half a fi").unwrap();

    let settings = AppSettings {
        volume_percent: 42,
        ..AppSettings::default()
    };
    save(&path, &settings).unwrap();
    save(&path, &settings).unwrap();

    let names: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["settings.json"]);
    assert_eq!(load(&path).volume_percent, 42);
}

#[test]
fn missing_file_yields_defaults() {
    assert_eq!(load(&temp_path("absent.json")), AppSettings::default());
}

#[test]
fn corrupt_json_yields_defaults() {
    let path = temp_path("corrupt.json");
    fs::write(&path, "{ not json at all ").unwrap();
    assert_eq!(load(&path), AppSettings::default());
}

#[test]
fn missing_settings_key_yields_defaults_without_migrating() {
    let path = temp_path("no-settings-key.json");
    fs::write(&path, r#"{"other":{}}"#).unwrap();
    let (settings, error) = load_and_migrate(&path);
    assert!(error.is_none());
    assert_eq!(settings, AppSettings::default());
    assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"other":{}}"#);
}

#[test]
fn out_of_range_values_are_clamped() {
    let settings = AppSettings::from_stored(&stored(
        r#"{
            "version": 2,
            "retentionMinutes": 100000,
            "retentionCapacityGb": -5,
            "sessionLifetimeDays": 9999,
            "volumePercent": 250,
            "frameRate": 144
        }"#,
    ));
    assert_eq!(settings.retention_minutes, MAX_RETENTION_MINUTES);
    assert_eq!(settings.retention_capacity_gb, MIN_RETENTION_CAPACITY_GB);
    assert_eq!(settings.session_lifetime_days, MAX_SESSION_LIFETIME_DAYS);
    assert_eq!(settings.volume_percent, MAX_VOLUME_PERCENT);
    assert_eq!(settings.frame_rate, DEFAULT_FRAME_RATE);
}

#[test]
fn non_integer_numbers_round_like_the_frontend() {
    let settings = AppSettings::from_stored(&stored(r#"{"version":2,"retentionMinutes":15.6}"#));
    assert_eq!(settings.retention_minutes, 16);
}

#[test]
fn wrong_typed_fields_fall_back_per_field() {
    let settings = AppSettings::from_stored(&stored(
        r#"{"version":2,"retentionMinutes":"lots","muted":"yes","includeCursor":false}"#,
    ));
    assert_eq!(settings.retention_minutes, DEFAULT_RETENTION_MINUTES);
    assert!(!settings.muted);
    // The neighbouring valid field survives instead of being discarded.
    assert!(!settings.include_cursor);
}

#[test]
fn version_one_migrates_to_thumbnail_and_is_written_back() {
    let path = temp_path("v1.json");
    fs::write(
        &path,
        r#"{"settings":{"version":1,"sessionViewMode":"list"}}"#,
    )
    .unwrap();
    let (settings, error) = load_and_migrate(&path);
    assert!(error.is_none());
    assert_eq!(settings.version, SETTINGS_VERSION);
    assert_eq!(settings.session_view_mode, SessionViewMode::Thumbnail);
    let reloaded = load(&path);
    assert_eq!(reloaded, settings);
    assert_eq!(reloaded.version, SETTINGS_VERSION);
}

/// A stored record with no `version` key at all is still a migration
/// (`from_stored` treats missing as version 0), so it must be written back
/// like any other pre-v2 file.
#[test]
fn versionless_record_is_written_back() {
    let path = temp_path("versionless.json");
    fs::write(&path, r#"{"settings":{"sessionViewMode":"list"}}"#).unwrap();
    let (settings, error) = load_and_migrate(&path);
    assert!(error.is_none());
    assert_eq!(settings.version, SETTINGS_VERSION);
    let reloaded = load(&path);
    assert_eq!(reloaded, settings);
    assert_eq!(reloaded.version, SETTINGS_VERSION);
}

#[test]
fn missing_version_migrates_too() {
    let settings = AppSettings::from_stored(&stored(r#"{"sessionViewMode":"list"}"#));
    assert_eq!(settings.version, SETTINGS_VERSION);
    assert_eq!(settings.session_view_mode, SessionViewMode::Thumbnail);
}

#[test]
fn a_version_two_list_choice_is_not_bounced_to_thumbnail() {
    let settings = AppSettings::from_stored(&stored(r#"{"version":2,"sessionViewMode":"list"}"#));
    assert_eq!(settings.session_view_mode, SessionViewMode::List);
}

#[test]
fn an_unrecognised_view_mode_falls_back_to_the_default() {
    let settings = AppSettings::from_stored(&stored(r#"{"version":2,"sessionViewMode":"grid"}"#));
    assert_eq!(settings.session_view_mode, SessionViewMode::List);
}

#[test]
fn an_empty_marker_hotkey_falls_back() {
    let settings = AppSettings::from_stored(&stored(r#"{"version":2,"hotkey":"   "}"#));
    assert_eq!(settings.hotkey, DEFAULT_HOTKEY);
}

/// t261025-3669: the record chord is unset unless the user set it. Absent and
/// empty both stay empty -- the marker's fallback to DEFAULT_HOTKEY would
/// register a chord nobody asked for -- on both read paths. t261025-034f: the
/// show-window chord is stored the same way.
#[test]
fn the_record_and_show_hotkeys_stay_unset_unless_a_value_is_stored() {
    for key in ["recordHotkey", "showHotkey"] {
        let field = |settings: &AppSettings| match key {
            "showHotkey" => settings.show_hotkey.clone(),
            _ => settings.record_hotkey.clone(),
        };
        for (json, expected) in [
            (r#"{"version":3}"#.to_owned(), ""),
            (format!(r#"{{"version":3,"{key}":"  "}}"#), ""),
            (
                format!(r#"{{"version":3,"{key}":"Ctrl+Alt+F9"}}"#),
                "Ctrl+Alt+F9",
            ),
        ] {
            assert_eq!(
                field(&AppSettings::from_stored(&stored(&json))),
                expected,
                "{json}"
            );
            let path = temp_path("record-hotkey.json");
            fs::write(&path, format!(r#"{{"settings":{json}}}"#)).unwrap();
            assert_eq!(field(&load(&path)), expected, "load {json}");
        }
    }
    // Unset is not written back at all.
    let path = temp_path("record-hotkey-unset.json");
    save(&path, &AppSettings::default()).unwrap();
    let written = fs::read_to_string(&path).unwrap();
    assert!(!written.contains("recordHotkey"));
    assert!(!written.contains("showHotkey"));
}

/// Task1090 removed clip saving. A record that still carries its two keys has
/// to load without complaint -- there is no `deny_unknown_fields` and
/// `from_stored` reads by name, so both are simply ignored.
#[test]
fn a_record_that_still_carries_the_clip_keys_loads_fine() {
    let settings = AppSettings::from_stored(&stored(
        r#"{"version":2,"hotkey":"Ctrl+Alt+M","clipHotkey":"Ctrl+Alt+M","clipSeconds":45}"#,
    ));
    assert_eq!(settings.hotkey, "Ctrl+Alt+M");

    // ...and through the typed path too, which is what `load` uses.
    let path = temp_path("legacy-clip.json");
    std::fs::write(
        &path,
        r#"{"settings":{"version":3,"hotkey":"Ctrl+Alt+M","clipHotkey":"Ctrl+Alt+M","clipSeconds":45}}"#,
    )
    .unwrap();
    assert_eq!(load(&path).hotkey, "Ctrl+Alt+M");
}

#[test]
fn save_then_load_round_trips_every_field() {
    let path = temp_path("roundtrip.json");
    let settings = AppSettings {
        // Non-empty on purpose, like the flags below: an empty list would pass
        // even if the key never landed (task1970). With metadata (task2560),
        // so the struct shape rides the same round trip.
        auto_capture_executables: vec![AutoCaptureApp {
            display_name: Some("サンプルゲーム".into()),
            name: "game_dx11.exe".into(),
            path: Some(r"D:\games\game_dx11.exe".into()),
        }],
        // Non-empty for the same reason (task3600).
        auto_capture_folders: vec![AutoCaptureFolder::at(r"D:\Games\Foo")],
        auto_start: true,
        buffer_directory: Some(r"D:\buffer".into()),
        // Non-default on purpose, like the two flags below: `false` would pass
        // even if the key never landed (task1430).
        capture_all_audio: true,
        // Non-default for the same reason: H.264 would pass even if the key
        // never landed (task1760).
        codec: RecordingCodec::Av1,
        // Non-default for the same reason as the folders around it: `None` is
        // skipped on write and would pass even if the key never landed
        // (task2970).
        clip_directory: Some(r"D:\Clips".into()),
        diagnostics_drawer_open: true,
        export_output_directory: Some(r"D:\clips".into()),
        export_size_limit_mb: Some(25),
        frame_rate: 30,
        hotkey: "Ctrl+Alt+M".into(),
        // Non-default: false is skipped on write.
        hotkey_passthrough: true,
        include_cursor: false,
        language: "en".into(),
        last_capture_executable: Some("game.exe".into()),
        // Non-default for the same reason (t261009-5ebd).
        mcp_enabled: true,
        mcp_port: 50123,
        muted: true,
        // Non-empty: empty is skipped on write (t261025-3669).
        record_hotkey: "Ctrl+Alt+F9".into(),
        show_hotkey: "Ctrl+Alt+F10".into(),
        retention_capacity_gb: 200,
        retention_minutes: 45,
        // Non-default on purpose, same reason as the panel flag below:
        // would pass even if the key never landed (round8 §3-1).
        ring_buffer_enabled: false,
        // Non-default on purpose: the round trip has to prove the *closed*
        // state survives, since `true` would pass even if the key never landed.
        review_panel_open: false,
        // Non-default on purpose: 10 is skipped on write.
        seek_seconds: 15,
        session_lifetime_days: 7,
        session_view_mode: SessionViewMode::Thumbnail,
        // Non-empty for the same reason as the lists above (t261002-577c).
        target_audio: [(
            "game_dx11.exe".to_owned(),
            TargetAudio {
                extras: vec![ExtraAudio {
                    source: ExtraAudioSource::Mic {
                        device_id: Some("{mic}".into()),
                        device_name: Some("Mic".into()),
                    },
                    enabled: false,
                    muted: true,
                    volume_percent: 55,
                }],
                muted: true,
                volume_percent: 80,
            },
        )]
        .into(),
        // Non-default, like the flags above: `false` is skipped on the way out
        // and would pass even if the key never landed.
        clip_month_grouping: true,
        // Non-default on purpose, same reason as the flags around it: `system`
        // is skipped on write and would pass even if the key never landed
        // (round16).
        theme: "light".into(),
        // All three non-default on purpose, same reason as the flags around
        // them (task t260920-2be2): the check flag is skipped on write while it
        // is `true`, and the other two while they are `false` / `None`, so the
        // default value of each would pass even if the key never landed.
        update_check_enabled: false,
        update_check_prompted: true,
        update_last_checked: Some(1_789_000_000),
        version: SETTINGS_VERSION,
        video_stage_hint_shown: Some(2),
        volume_percent: 42,
        // Maximized on purpose, same reason as the two flags above: `false`
        // would pass even if the key never landed (task2650).
        window_state: Some(WindowState {
            height: 800,
            maximized: true,
            width: 1200,
            x: 10,
            y: 20,
        }),
    };
    save(&path, &settings).unwrap();
    assert_eq!(load(&path), settings);
}

#[test]
fn frame_rates_match_what_the_capture_throttle_accepts() {
    for rate in 0u8..=120 {
        assert_eq!(
            crate::capture::FrameThrottle::new(rate).is_ok(),
            FRAME_RATES.contains(&rate),
            "frame rate {rate} disagrees with FrameThrottle::new"
        );
    }
}

#[test]
fn retention_bounds_match_the_ring_buffer() {
    let too_small = AppSettings::from_stored(&stored(r#"{"version":2,"retentionMinutes":0}"#));
    assert_eq!(too_small.retention_minutes, MIN_RETENTION_MINUTES);
    let too_large = AppSettings::from_stored(&stored(r#"{"version":2,"retentionMinutes":1441}"#));
    assert_eq!(too_large.retention_minutes, MAX_RETENTION_MINUTES);
    assert_eq!(
        AppSettings::default().retention_minutes,
        DEFAULT_RETENTION_MINUTES
    );
}

#[test]
fn default_path_lands_under_the_bundle_identifier() {
    let Some(path) = default_path() else {
        return;
    };
    assert!(
        path.ends_with(format!("{BUNDLE_IDENTIFIER}\\{STORE_FILE}")),
        "{path:?}"
    );
}

/// Task1080 flipped the default: recording continuously is opted into, so a
/// record with no key at all comes back off. Round8 §3-1 read the same absence
/// as "on"; existing installs therefore land on off once, which is the
/// accepted cost of the flip.
#[test]
fn a_record_without_the_ring_buffer_key_reads_as_off() {
    let stored = stored(r#"{"version":3}"#);
    assert!(!AppSettings::from_stored(&stored).ring_buffer_enabled);
    assert!(!AppSettings::default().ring_buffer_enabled);

    // And the default is still the state that is not written, so a saved
    // record stays as small as it was.
    let path = temp_path("ring-buffer.json");
    save(&path, &AppSettings::default()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        !text.contains("ringBufferEnabled"),
        "the default must not be written: {text}"
    );
}

/// Both explicit values are honoured, and the non-default one is written --
/// otherwise a user who turned the ring on would find it off next launch.
#[test]
fn an_explicit_ring_buffer_key_is_honoured_and_the_on_state_is_written() {
    assert!(
        AppSettings::from_stored(&stored(r#"{"version":3,"ringBufferEnabled":true}"#))
            .ring_buffer_enabled
    );
    assert!(
        !AppSettings::from_stored(&stored(r#"{"version":3,"ringBufferEnabled":false}"#))
            .ring_buffer_enabled
    );

    let path = temp_path("ring-buffer-on.json");
    let on = AppSettings {
        ring_buffer_enabled: true,
        ..Default::default()
    };
    save(&path, &on).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(r#""ringBufferEnabled": true"#), "{text}");
}

/// round8 §3-2: 0 is 「なし」 on the two retention limits and must survive both
/// validation paths. Everything else under the range still clamps up, so a
/// corrupt record is unchanged by this.
#[test]
fn zero_is_the_only_retention_value_that_is_not_clamped_up() {
    let none = AppSettings {
        retention_capacity_gb: 0,
        session_lifetime_days: 0,
        ..AppSettings::default()
    };
    let validated = none.validated();
    assert_eq!(validated.retention_capacity_gb, 0);
    assert_eq!(validated.session_lifetime_days, 0);

    let zeroes = stored(r#"{"retentionCapacityGb":0,"sessionLifetimeDays":0}"#);
    let loaded = AppSettings::from_stored(&zeroes);
    assert_eq!(loaded.retention_capacity_gb, 0);
    assert_eq!(loaded.session_lifetime_days, 0);

    // Under the range but not the sentinel: still the old behaviour.
    let negative = stored(r#"{"retentionCapacityGb":-5,"sessionLifetimeDays":-1}"#);
    let loaded = AppSettings::from_stored(&negative);
    assert_eq!(loaded.retention_capacity_gb, MIN_RETENTION_CAPACITY_GB);
    assert_eq!(loaded.session_lifetime_days, MIN_SESSION_LIFETIME_DAYS);

    let too_small = AppSettings {
        retention_capacity_gb: -5,
        session_lifetime_days: -1,
        ..AppSettings::default()
    }
    .validated();
    assert_eq!(too_small.retention_capacity_gb, MIN_RETENTION_CAPACITY_GB);
    assert_eq!(too_small.session_lifetime_days, MIN_SESSION_LIFETIME_DAYS);
}

/// Task1430: the toggle that replaced the per-application track list. Both
/// readers -- serde and the stored-map path -- have to agree, and both have to
/// read an absent key as off.
#[test]
fn capture_all_audio_round_trips_and_defaults_to_off() {
    // Off is not written at all, so a record made before this task does not
    // gain the key just by being loaded and saved.
    let json = serde_json::to_string(&AppSettings::default().validated()).unwrap();
    assert!(!json.contains("captureAllAudio"), "{json}");

    let on = AppSettings {
        capture_all_audio: true,
        ..AppSettings::default()
    }
    .validated();
    let json = serde_json::to_string(&on).unwrap();
    assert!(json.contains(r#""captureAllAudio":true"#), "{json}");

    let stored: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(r#"{"captureAllAudio": true}"#).unwrap();
    assert!(AppSettings::from_stored(&stored).capture_all_audio);

    let stored: serde_json::Map<String, serde_json::Value> = serde_json::from_str(r#"{}"#).unwrap();
    assert!(!AppSettings::from_stored(&stored).capture_all_audio);
}

/// t261009-5ebd: the MCP server is off and on 47824 by default, and neither key
/// is written while it is the default; a port below 1024 or past u16 is clamped.
#[test]
fn mcp_settings_round_trip_default_off_and_clamp_the_port() {
    let json = serde_json::to_string(&AppSettings::default().validated()).unwrap();
    assert!(!json.contains("mcpEnabled"), "{json}");
    assert!(!json.contains("mcpPort"), "{json}");
    let defaults = AppSettings::from_stored(&stored("{}"));
    assert!(!defaults.mcp_enabled);
    assert_eq!(defaults.mcp_port, DEFAULT_MCP_PORT);
    assert_eq!(DEFAULT_MCP_PORT, 47824);

    let on = AppSettings {
        mcp_enabled: true,
        mcp_port: 50000,
        ..AppSettings::default()
    }
    .validated();
    let json = serde_json::to_string(&on).unwrap();
    assert!(json.contains(r#""mcpEnabled":true"#), "{json}");
    assert!(json.contains(r#""mcpPort":50000"#), "{json}");
    let back = AppSettings::from_stored(&stored(&json));
    assert!(back.mcp_enabled);
    assert_eq!(back.mcp_port, 50000);

    let read = AppSettings::from_stored(&stored(r#"{"mcpEnabled": true, "mcpPort": 50001}"#));
    assert!(read.mcp_enabled);
    assert_eq!(read.mcp_port, 50001);
    for (raw, want) in [
        ("80", MIN_MCP_PORT),
        ("-5", MIN_MCP_PORT),
        ("70000", u16::MAX),
        (r#""x""#, DEFAULT_MCP_PORT),
    ] {
        let read = AppSettings::from_stored(&stored(&format!(r#"{{"mcpPort": {raw}}}"#)));
        assert_eq!(read.mcp_port, want, "{raw}");
    }
}

/// Task1970: the list of executables whose launch records itself. Nobody has
/// registered anything on a fresh install, so the key must not appear in a
/// file that predates the feature just because it was loaded and saved -- and
/// the stored-map reader has to tolerate a hand-edited array, which is how
/// this task is verified before task1980 builds the UI for it.
#[test]
fn auto_capture_executables_round_trip_and_stay_absent_while_empty() {
    let json = serde_json::to_string(&AppSettings::default().validated()).unwrap();
    assert!(!json.contains("autoCaptureExecutables"), "{json}");

    // A metadata-less entry stays a bare string on the way out (task2560):
    // a hand-edited file must not change shape on its first save.
    let registered = AppSettings {
        auto_capture_executables: vec![AutoCaptureApp::named("game_dx11.exe")],
        ..AppSettings::default()
    }
    .validated();
    let json = serde_json::to_string(&registered).unwrap();
    assert!(
        json.contains(r#""autoCaptureExecutables":["game_dx11.exe"]"#),
        "{json}"
    );

    let stored: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(r#"{"autoCaptureExecutables": ["a.exe", "b.exe"]}"#).unwrap();
    assert_eq!(
        AppSettings::from_stored(&stored).auto_capture_executables,
        vec![
            AutoCaptureApp::named("a.exe"),
            AutoCaptureApp::named("b.exe")
        ]
    );

    // One bad element loses that element, not the whole registration: a typo
    // in a hand-edited file must not silently switch the feature off.
    let stored: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(r#"{"autoCaptureExecutables": ["a.exe", 7]}"#).unwrap();
    assert_eq!(
        AppSettings::from_stored(&stored).auto_capture_executables,
        vec![AutoCaptureApp::named("a.exe")]
    );

    let stored: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(r#"{"autoCaptureExecutables": "a.exe"}"#).unwrap();
    assert!(AppSettings::from_stored(&stored)
        .auto_capture_executables
        .is_empty());

    let stored: serde_json::Map<String, serde_json::Value> = serde_json::from_str(r#"{}"#).unwrap();
    assert!(AppSettings::from_stored(&stored)
        .auto_capture_executables
        .is_empty());
}

/// Task3600: the folder rules are their own key, absent while empty for the
/// same reason `autoCaptureExecutables` is -- a file written before this task
/// must not gain the key just by being loaded and saved. Registered by hand
/// until task3610 builds the button, so the stored-map reader has to tolerate a
/// hand-edited array the same way.
#[test]
fn auto_capture_folders_round_trip_and_stay_absent_while_empty() {
    let json = serde_json::to_string(&AppSettings::default().validated()).unwrap();
    assert!(!json.contains("autoCaptureFolders"), "{json}");

    // A rule with default flags keeps the shape a person would write.
    let registered = AppSettings {
        auto_capture_folders: vec![AutoCaptureFolder::at(r"D:\Games\Foo")],
        ..AppSettings::default()
    }
    .validated();
    let json = serde_json::to_string(&registered).unwrap();
    assert!(
        json.contains(r#""autoCaptureFolders":[{"path":"D:\\Games\\Foo"}]"#),
        "{json}"
    );

    let record = stored(r#"{"autoCaptureFolders": [{"path": "D:\\Games\\Foo"}]}"#);
    assert_eq!(
        AppSettings::from_stored(&record).auto_capture_folders,
        vec![AutoCaptureFolder::at(r"D:\Games\Foo")]
    );

    // One bad element loses that element, not the whole list: a typo in a
    // hand-edited file must not silently switch the feature off. An entry with
    // no `path` is one of those -- there is nothing to match against.
    let record = stored(
        r#"{"autoCaptureFolders": [{"path": "D:\\Games\\Foo"}, 7, {"captureMonitor": true}]}"#,
    );
    assert_eq!(
        AppSettings::from_stored(&record).auto_capture_folders,
        vec![AutoCaptureFolder::at(r"D:\Games\Foo")]
    );

    // Not an array, and absent: both are "nothing registered".
    let record = stored(r#"{"autoCaptureFolders": "D:\\Games\\Foo"}"#);
    assert!(AppSettings::from_stored(&record)
        .auto_capture_folders
        .is_empty());
    let record = stored(r#"{}"#);
    assert!(AppSettings::from_stored(&record)
        .auto_capture_folders
        .is_empty());
}

/// Task2560: no save drops an entry's display metadata. Written after a
/// registration was seen turning back into a bare string in the real file:
/// the loss is at *registration* time -- the review toggle resolves display
/// name and path from the running process, so re-registering an app that has
/// since exited stores neither -- and never on the way through `save`, which
/// this pins so the two cannot be confused again.
#[test]
fn saving_keeps_auto_capture_metadata() {
    let path = temp_path("auto-capture-metadata.json");
    let registered = AppSettings {
        auto_capture_executables: vec![AutoCaptureApp {
            display_name: Some("Example Game".into()),
            name: "example_game.exe".into(),
            path: Some(r"F:\Games\Example\example_game.exe".into()),
        }],
        ..AppSettings::default()
    };
    save(&path, &registered).expect("the settings file must be writable");
    // Twice: `save` reads the file back in, so a shape only the second write
    // could break would be missed by one round.
    let once = load(&path);
    save(&path, &once).expect("the settings file must be writable");
    assert_eq!(
        load(&path).auto_capture_executables,
        registered.auto_capture_executables
    );
}

/// Task2560: entries are string-or-struct, both ways round. A bare string and
/// a metadata struct can share one list, each keeping its own shape across a
/// serialize-deserialize round trip.
#[test]
fn auto_capture_entries_round_trip_string_and_struct_shapes() {
    let with_metadata = AutoCaptureApp {
        display_name: Some("ペイント".into()),
        name: "mspaint.exe".into(),
        path: Some(r"C:\Windows\System32\mspaint.exe".into()),
    };
    // Struct out, alphabetical camelCase keys; string out for the plain one.
    assert_eq!(
        serde_json::to_string(&with_metadata).unwrap(),
        r#"{"displayName":"ペイント","name":"mspaint.exe","path":"C:\\Windows\\System32\\mspaint.exe"}"#
    );
    assert_eq!(
        serde_json::to_string(&AutoCaptureApp::named("game.exe")).unwrap(),
        r#""game.exe""#
    );

    // A mixed list survives a full round trip element by element.
    let mixed = vec![AutoCaptureApp::named("game.exe"), with_metadata.clone()];
    let json = serde_json::to_string(&mixed).unwrap();
    assert_eq!(
        serde_json::from_str::<Vec<AutoCaptureApp>>(&json).unwrap(),
        mixed
    );

    // Partial metadata is still a struct -- only the all-None entry collapses
    // back to a string.
    let path_only = AutoCaptureApp {
        path: Some(r"C:\game\game.exe".into()),
        ..AutoCaptureApp::named("game.exe")
    };
    let json = serde_json::to_string(&path_only).unwrap();
    assert_eq!(json, r#"{"name":"game.exe","path":"C:\\game\\game.exe"}"#);
    assert_eq!(
        serde_json::from_str::<AutoCaptureApp>(&json).unwrap(),
        path_only
    );

    // A struct without a name is a bad element, not a nameless registration --
    // `auto_capture_apps` drops it the way it drops a number.
    assert!(serde_json::from_str::<AutoCaptureApp>(r#"{"path":"C:\\x.exe"}"#).is_err());
    let stored: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
        r#"{"autoCaptureExecutables": [{"path":"C:\\x.exe"}, {"name":"kept.exe"}]}"#,
    )
    .unwrap();
    assert_eq!(
        AppSettings::from_stored(&stored).auto_capture_executables,
        vec![AutoCaptureApp::named("kept.exe")]
    );
}

/// 2026-10-03: auto capture always records the window. A `captureMonitor`
/// saved before that, on an app or a folder rule, loads without losing the
/// registration and is gone from the next save.
#[test]
fn a_stored_capture_monitor_flag_is_dropped_and_the_registration_kept() {
    let stored: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
        r#"{"autoCaptureExecutables": [{"captureMonitor":true,"name":"game.exe"}],
            "autoCaptureFolders": [{"captureMonitor":true,"path":"C:\\Games"}]}"#,
    )
    .unwrap();
    let loaded = AppSettings::from_stored(&stored);
    assert_eq!(
        loaded.auto_capture_executables,
        vec![AutoCaptureApp::named("game.exe")]
    );
    assert_eq!(
        loaded.auto_capture_folders,
        vec![AutoCaptureFolder::at(r"C:\Games")]
    );
    let json = serde_json::to_string(&loaded).unwrap();
    assert!(!json.contains("captureMonitor"), "{json}");
    assert!(
        json.contains(r#""autoCaptureExecutables":["game.exe"]"#),
        "{json}"
    );
}

/// Task1760: AV1 is opt-in, so the key exists only once somebody opted in.
/// Every other value -- absent, misspelled, a codec this build never had --
/// has to land on H.264, the one codec every machine can play back.
#[test]
fn codec_round_trips_and_defaults_to_h264() {
    let json = serde_json::to_string(&AppSettings::default().validated()).unwrap();
    assert!(!json.contains("codec"), "{json}");

    let av1 = AppSettings {
        codec: RecordingCodec::Av1,
        ..AppSettings::default()
    }
    .validated();
    let json = serde_json::to_string(&av1).unwrap();
    assert!(json.contains(r#""codec":"av1""#), "{json}");
    // The save path must not quietly reset a codec the user chose.
    assert_eq!(av1.codec, RecordingCodec::Av1);

    assert_eq!(
        AppSettings::from_stored(&stored(r#"{"codec":"av1"}"#)).codec,
        RecordingCodec::Av1
    );
    for fixture in [r#"{}"#, r#"{"codec":"hevc"}"#, r#"{"codec":7}"#] {
        assert_eq!(
            AppSettings::from_stored(&stored(fixture)).codec,
            RecordingCodec::H264,
            "{fixture}"
        );
    }
}

/// The per-application track list is gone (task1430), but the settings.json
/// files that hold it are not. Both readers have to walk straight past the old
/// key rather than failing over it, and land on the new toggle's default.
#[test]
fn a_settings_file_holding_the_removed_audio_track_list_still_loads() {
    let path = temp_path("legacy-audio-tracks.json");
    std::fs::write(
        &path,
        r#"{"settings":{"version":3,"hotkey":"Ctrl+Alt+M","audioTrackExecutables":["Discord.exe","chrome.exe"]}}"#,
    )
    .unwrap();
    let loaded = load(&path);
    assert_eq!(loaded.hotkey, "Ctrl+Alt+M");
    assert!(!loaded.capture_all_audio);

    let stored: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(r#"{"audioTrackExecutables": ["a.exe", 7]}"#).unwrap();
    assert!(!AppSettings::from_stored(&stored).capture_all_audio);
}

/// t261002-577c: each target's added sounds and volumes survive a save and a
/// reload, keyed by the lowercased executable name -- and a file written
/// before the key existed neither loses anything nor gains `targetAudio`.
#[test]
fn per_target_audio_round_trips_and_an_old_file_does_not_gain_the_key() {
    let path = temp_path("target-audio.json");
    let mut settings = AppSettings::default();
    let mut game = TargetAudio::default();
    game.add(ExtraAudioSource::App {
        name: "Discord.exe".into(),
        display_name: Some("Discord".into()),
        path: None,
    });
    game.add(ExtraAudioSource::Mic {
        device_id: None,
        device_name: Some("Mic".into()),
    });
    game.extras[0].volume_percent = 40;
    game.extras[1].muted = true;
    game.volume_percent = 70;
    settings
        .target_audio
        .insert("Game.EXE".into(), game.clone());
    settings
        .target_audio
        .insert(SCREEN_AUDIO_KEY.into(), TargetAudio::default());
    save(&path, &settings).unwrap();
    let loaded = load(&path);
    assert_eq!(loaded.target_audio.get("game.exe"), Some(&game));
    assert_eq!(
        loaded.target_audio.get(SCREEN_AUDIO_KEY),
        Some(&TargetAudio::default())
    );
    assert_eq!(loaded.target_audio.len(), 2);

    // An old record: loads, and its rewrite carries no `targetAudio`.
    let old = temp_path("target-audio-old.json");
    std::fs::write(&old, r#"{"settings":{"version":2,"hotkey":"Ctrl+Alt+M"}}"#).unwrap();
    let loaded = load(&old);
    assert!(loaded.target_audio.is_empty());
    save(&old, &loaded).unwrap();
    assert!(!std::fs::read_to_string(&old)
        .unwrap()
        .contains("targetAudio"));
}

/// One unreadable target loses that target alone; a volume past 100 is
/// clamped rather than kept.
#[test]
fn a_bad_target_audio_entry_is_dropped_on_its_own() {
    let loaded = AppSettings::from_stored(&stored(
        r#"{"targetAudio":{
            "a.exe":{"extras":[{"source":{"kind":"app","name":"b.exe"}}],"volumePercent":250},
            "bad.exe":{"extras":"nope"},
            "c.exe":{"extras":[{"source":{"kind":"mic"},"enabled":false}]}
        }}"#,
    ));
    assert_eq!(loaded.target_audio.len(), 2);
    let a = &loaded.target_audio["a.exe"];
    assert_eq!(a.volume_percent, 100);
    assert!(a.extras[0].enabled, "absent enabled means on");
    assert!(!loaded.target_audio["c.exe"].extras[0].enabled);
}

/// The key every target is remembered by: any monitor shares one, a window
/// goes by its executable in any case, and an unreadable one has none.
#[test]
fn target_audio_keys() {
    assert_eq!(
        target_audio_key(None, true).as_deref(),
        Some(SCREEN_AUDIO_KEY)
    );
    assert_eq!(
        target_audio_key(Some("Game.exe"), true).as_deref(),
        Some(SCREEN_AUDIO_KEY)
    );
    assert_eq!(
        target_audio_key(Some("Game.EXE"), false).as_deref(),
        Some("game.exe")
    );
    assert_eq!(target_audio_key(Some("  "), false), None);
    assert_eq!(target_audio_key(None, false), None);
}

/// Every executable-name comparison goes through one key: a hand-edited
/// ` Discord.EXE ` is `discord.exe`, and a different program stays different.
#[test]
fn executable_names_compare_trimmed_and_case_folded() {
    assert_eq!(executable_key(" Discord.EXE "), "discord.exe");
    assert!(same_executable(" Discord.EXE", "discord.exe "));
    assert!(!same_executable("discord.exe", "discord2.exe"));
}

/// The sweep's limits: a limit not in force is 0, a set one is its bytes and
/// days.
#[test]
fn retention_limits_read_none_as_zero_and_gb_as_bytes() {
    let mut settings = AppSettings {
        retention_capacity_gb: RETENTION_NONE,
        session_lifetime_days: RETENTION_NONE,
        ..AppSettings::default()
    };
    assert_eq!(settings.retention_limits(), (0, 0));
    settings.retention_capacity_gb = 200;
    settings.session_lifetime_days = 14;
    assert_eq!(settings.retention_limits(), (200 * 1024 * 1024 * 1024, 14));
}

/// Adding what is already there switches it back on in place; on/off finds
/// entries by what the caller matches.
#[test]
fn adding_an_existing_sound_turns_it_back_on_where_it_was() {
    let app = |name: &str| ExtraAudioSource::App {
        name: name.into(),
        display_name: None,
        path: None,
    };
    let mut audio = TargetAudio::default();
    audio.add(app("a.exe"));
    audio.add(app("b.exe"));
    assert!(audio.set_enabled(|source| source.same_as(&app("A.EXE")), false));
    assert!(!audio.extras[0].enabled);
    audio.extras[0].volume_percent = 30;
    audio.add(app("a.exe"));
    assert_eq!(audio.extras.len(), 2);
    assert!(audio.extras[0].enabled);
    assert_eq!(audio.extras[0].volume_percent, 30);
    assert!(!audio.set_enabled(
        |source| matches!(source, ExtraAudioSource::Mic { .. }),
        true
    ));
}
