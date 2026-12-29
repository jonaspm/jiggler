use jiggler::config::{Config, CONFIG_FILE_NAME};
use jiggler::hotkey::Hotkey;
use std::fs;
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

/// Defaults must match the approved product behavior exactly.
#[test]
fn defaults_match_approved_values() {
    let config = Config::default();
    assert_eq!(config.interval_ms, 1_000);
    assert_eq!(config.move_x, 2);
    assert_eq!(config.move_y, 2);
    assert_eq!(config.hotkey, Hotkey::default());
    assert_eq!(config.hotkey.format(), "Ctrl+Alt+J");
    assert!(config.toast_enabled);
    assert_eq!(config.toast_alpha, 178);
    assert!(config.validate().is_ok());
}

/// Both interval boundaries and axis boundaries are inclusive.
#[test]
fn accepts_inclusive_boundaries() {
    for config in [
        Config {
            interval_ms: 100,
            move_x: 0,
            move_y: 100,
            hotkey: Hotkey::default(),
            ..Config::default()
        },
        Config {
            interval_ms: 300_000,
            move_x: 100,
            move_y: 0,
            hotkey: Hotkey::default(),
            ..Config::default()
        },
        Config {
            interval_ms: 1_000,
            move_x: 0,
            move_y: 0,
            hotkey: Hotkey::default(),
            ..Config::default()
        },
    ] {
        assert_eq!(
            config.validate().is_ok(),
            config.move_x != 0 || config.move_y != 0
        );
    }
}

/// Values outside either interval boundary are rejected.
#[test]
fn rejects_out_of_range_intervals() {
    for interval_ms in [0, 99, 300_001, u64::MAX] {
        let error = Config {
            interval_ms,
            move_x: 2,
            move_y: 2,
            hotkey: Hotkey::default(),
            ..Config::default()
        }
        .validate()
        .unwrap_err();
        assert!(error.contains("100"));
        assert!(error.contains("300000"));
    }
}

/// Axis magnitudes may be zero individually, but never negative, too large, or both zero.
#[test]
fn rejects_invalid_axis_magnitudes() {
    for (move_x, move_y) in [(-1, 2), (2, -1), (101, 2), (2, 101), (0, 0)] {
        assert!(Config {
            interval_ms: 1_000,
            move_x,
            move_y,
            hotkey: Hotkey::default(),
            ..Config::default()
        }
        .validate()
        .is_err());
    }
}

/// A missing file is a normal first launch and must not create or warn.
#[test]
fn missing_config_uses_defaults_without_warning() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let loaded = jiggler::config::load_from(&path);
    assert_eq!(loaded.config, Config::default());
    assert!(loaded.warning.is_none());
    assert!(!path.exists());
}

/// Valid configuration is loaded without changing the source file.
#[test]
fn loads_valid_config_without_rewriting() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = "interval_ms = 250\nmove_x = 3\nmove_y = 4\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert_eq!(
        loaded.config,
        Config {
            interval_ms: 250,
            move_x: 3,
            move_y: 4,
            hotkey: Hotkey::default(),
            ..Config::default()
        }
    );
    assert!(loaded.warning.is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), source);
}

/// Syntactically valid TOML with invalid values falls back and preserves the original bytes.
#[test]
fn invalid_config_is_preserved_and_warned() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 99\nmove_x = 2\nmove_y = 2\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert_eq!(loaded.config, Config::default());
    assert!(loaded.warning.as_deref().unwrap().contains("invalid"));
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// Corrupt TOML also falls back without overwriting the user's file.
#[test]
fn corrupt_config_is_preserved_and_warned() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = [not valid\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert_eq!(loaded.config, Config::default());
    assert!(loaded.warning.is_some());
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// Non-UTF-8 input is corrupt and must not be lost during fallback.
#[test]
fn non_utf8_config_is_preserved_and_warned() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = [0xff, 0xfe, 0x00];
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert_eq!(loaded.config, Config::default());
    assert!(loaded.warning.is_some());
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// Saving creates the parent directory, emits all fields, and can replace an existing file.
#[test]
fn save_creates_and_replaces_config() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("nested").join(CONFIG_FILE_NAME);
    let first = Config {
        interval_ms: 500,
        move_x: 1,
        move_y: 7,
        hotkey: Hotkey::default(),
        ..Config::default()
    };
    first.save_to(&path).unwrap();
    assert_eq!(jiggler::config::load_from(&path).config, first);

    let second = Config {
        interval_ms: 2_000,
        move_x: 8,
        move_y: 1,
        hotkey: Hotkey::default(),
        ..Config::default()
    };
    second.save_to(&path).unwrap();
    assert_eq!(jiggler::config::load_from(&path).config, second);
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 6);
}

/// Invalid values never reach disk, even if a caller bypasses UI validation.
#[test]
fn save_rejects_invalid_config() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let invalid = Config {
        interval_ms: 1,
        move_x: 2,
        move_y: 2,
        hotkey: Hotkey::default(),
        ..Config::default()
    };
    assert!(invalid.save_to(&path).is_err());
    assert!(!path.exists());
}

/// A failed replacement preserves the existing destination and removes temporary data.
#[test]
fn failed_save_preserves_existing_destination() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    fs::create_dir(&path).unwrap();
    let sentinel = path.join("keep.txt");
    fs::write(&sentinel, b"preserve me").unwrap();

    let config = Config::default();
    assert!(config.save_to(&path).is_err());
    assert!(path.is_dir());
    assert_eq!(fs::read(&sentinel).unwrap(), b"preserve me");
    assert!(!directory.path().join("config.toml.tmp").exists());
    assert!(fs::read_dir(directory.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

/// Saving must not touch a stale fixed-name temporary file from another run.
#[test]
fn save_ignores_stale_fixed_temp_file() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let stale = directory.path().join("config.toml.tmp");
    fs::write(&stale, b"other session data").unwrap();

    Config::default().save_to(&path).unwrap();
    assert_eq!(fs::read(&stale).unwrap(), b"other session data");
    assert_eq!(jiggler::config::load_from(&path).config, Config::default());
    assert!(fs::read_dir(directory.path()).unwrap().all(|entry| {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        !name.ends_with(".tmp") || name == "config.toml.tmp"
    }));
}

/// Concurrent writers never share temp files; replace contention fails cleanly.
#[test]
fn concurrent_saves_leave_valid_config_without_temp_files() {
    let directory = tempdir().unwrap();
    let path = Arc::new(directory.path().join(CONFIG_FILE_NAME));
    let barrier = Arc::new(Barrier::new(8));
    let configs: Vec<Config> = (0..8)
        .map(|index| Config {
            interval_ms: 1_000 + index * 100,
            move_x: index as i32 + 1,
            move_y: 8 - index as i32,
            hotkey: Hotkey::default(),
            ..Config::default()
        })
        .collect();

    let mut threads = Vec::new();
    for config in configs.clone() {
        let path = Arc::clone(&path);
        let barrier = Arc::clone(&barrier);
        threads.push(std::thread::spawn(move || {
            barrier.wait();
            config.save_to(&path)
        }));
    }
    let mut successes = 0;
    for thread in threads {
        match thread.join().unwrap() {
            Ok(()) => successes += 1,
            Err(error) => assert!(
                error.contains("Could not replace settings file"),
                "unexpected temp-file race: {error}"
            ),
        }
    }
    assert!(
        successes > 0,
        "at least one atomic replacement must succeed"
    );

    let loaded = jiggler::config::load_from(&path).config;
    assert!(configs.contains(&loaded));
    assert!(fs::read_dir(directory.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

/// A file written before this feature must gain the default shortcut silently.
#[test]
fn missing_hotkey_key_uses_default() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 1000\nmove_x = 2\nmove_y = 2\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);

    assert_eq!(loaded.config.hotkey, Hotkey::default());
    assert_eq!(loaded.config.hotkey.format(), "Ctrl+Alt+J");
    assert!(loaded.warning.is_none());
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// `hotkey = ""` disables registration and survives a save/load round trip.
#[test]
fn disabled_hotkey_round_trips() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 1000\nmove_x = 2\nmove_y = 2\nhotkey = \"\"\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert_eq!(loaded.config.hotkey, Hotkey::Disabled);
    assert!(loaded.warning.is_none());
    assert_eq!(loaded.config.hotkey.registration(), None);

    loaded.config.save_to(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("hotkey = \"\""), "unexpected text: {text}");
    assert_eq!(
        jiggler::config::load_from(&path).config.hotkey,
        Hotkey::Disabled
    );
}

/// A shortcut without a modifier falls back, warns, and preserves the file.
#[test]
fn invalid_hotkey_is_preserved_and_warned() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 1000\nmove_x = 2\nmove_y = 2\nhotkey = \"J\"\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);

    assert_eq!(loaded.config, Config::default());
    let warning = loaded.warning.as_deref().unwrap();
    assert!(
        warning.contains("must include"),
        "unexpected warning: {warning}"
    );
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// An unknown key name is rejected with the same preserve-and-warn behavior.
#[test]
fn unknown_hotkey_key_name_is_preserved_and_warned() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 1000\nmove_x = 2\nmove_y = 2\nhotkey = \"Ctrl+Foo\"\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);

    assert_eq!(loaded.config, Config::default());
    assert!(loaded.warning.is_some());
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// A non-string `hotkey` is a TOML type error and must not overwrite the file.
#[test]
fn non_string_hotkey_is_preserved_and_warned() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 1000\nmove_x = 2\nmove_y = 2\nhotkey = 5\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);

    assert_eq!(loaded.config, Config::default());
    assert!(loaded.warning.is_some());
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// Saving always writes canonical text, whatever spelling was loaded.
#[test]
fn save_writes_canonical_hotkey_text() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = "interval_ms = 1000\nmove_x = 2\nmove_y = 2\nhotkey = \"control+ alt +j\"\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert!(loaded.warning.is_none());
    assert_eq!(loaded.config.hotkey.format(), "Ctrl+Alt+J");

    loaded.config.save_to(&path).unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert!(
        text.contains("hotkey = \"Ctrl+Alt+J\""),
        "unexpected text: {text}"
    );
}

/// An out-of-table key built in code never reaches disk.
#[test]
fn save_rejects_invalid_hotkey() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let invalid = Config {
        interval_ms: 1_000,
        move_x: 2,
        move_y: 2,
        // VK_SNAPSHOT is deliberately absent from the supported key table.
        hotkey: Hotkey::Bound {
            modifiers: 2,
            key: 0x2C,
        },
        ..Config::default()
    };

    assert!(invalid.save_to(&path).is_err());
    assert!(!path.exists());
}

/// TOML-valid spellings written before the hand parser still load:
/// underscore digit separators, `+` on signed axes, and a `#` comment
/// immediately after an integer value (no intervening space).
#[test]
fn toml_compat_spellings_load() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 1_000\nmove_x = +2\nmove_y = 1_0#note\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert!(loaded.warning.is_none(), "warning: {:?}", loaded.warning);
    assert_eq!(loaded.config.interval_ms, 1_000);
    assert_eq!(loaded.config.move_x, 2);
    assert_eq!(loaded.config.move_y, 10);
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// Malformed digit groups are still corrupt (preserved + warned), even
/// though well-formed underscore separators load.
#[test]
fn malformed_digit_groups_are_corrupt() {
    for source in [
        &b"interval_ms = 1__000\n"[..],
        b"interval_ms = _1000\n",
        b"interval_ms = 1000_\n",
        b"move_x = ++2\n",
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join(CONFIG_FILE_NAME);
        fs::write(&path, source).unwrap();
        let loaded = jiggler::config::load_from(&path);
        assert_eq!(loaded.config, Config::default(), "{source:?}");
        assert!(loaded.warning.is_some(), "{source:?}");
        assert_eq!(fs::read(&path).unwrap(), source);
    }
}

/// Unknown keys are corrupt under the hand parser (deliberate break from
/// the old serde ignore-unknown behavior): defaults + warning, file kept.
#[test]
fn unknown_key_is_corrupt_and_preserved() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 1000\nmove_x = 2\nmove_y = 2\nextra_key = 1\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert_eq!(loaded.config, Config::default());
    let warning = loaded.warning.as_deref().unwrap();
    assert!(warning.contains("extra_key"), "warning: {warning}");
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// Pre-toast four-key files load toast defaults silently and stay byte-identical.
#[test]
fn legacy_four_key_config_loads_toast_defaults_without_warning() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"interval_ms = 750\nmove_x = 3\nmove_y = 4\nhotkey = \"Ctrl+Alt+K\"\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert!(loaded.warning.is_none(), "warning: {:?}", loaded.warning);
    assert!(loaded.config.toast_enabled);
    assert_eq!(loaded.config.toast_alpha, 178);
    assert_eq!(
        loaded.config,
        Config {
            interval_ms: 750,
            move_x: 3,
            move_y: 4,
            hotkey: Hotkey::parse("Ctrl+Alt+K").unwrap(),
            ..Config::default()
        }
    );
    assert_eq!(fs::read(&path).unwrap(), source);
}

/// Non-default toast settings round trip and serialize after `hotkey` in exact order.
#[test]
fn toast_settings_round_trip_and_line_order() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let config = Config {
        toast_enabled: false,
        toast_alpha: 90,
        ..Config::default()
    };

    config.save_to(&path).unwrap();
    let loaded = jiggler::config::load_from(&path);
    assert_eq!(loaded.warning, None);
    assert_eq!(loaded.config, config);

    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(
        text,
        "interval_ms = 1000\nmove_x = 2\nmove_y = 2\nhotkey = \"Ctrl+Alt+J\"\ntoast_enabled = false\ntoast_alpha = 90\n"
    );
    assert!(text.ends_with("toast_enabled = false\ntoast_alpha = 90\n"));
}

/// Toast alpha is inclusive 20..=255; out-of-range values warn and keep file bytes.
#[test]
fn toast_alpha_bounds_and_corrupt_fallback() {
    for alpha in [20, 255] {
        assert!(Config {
            toast_alpha: alpha,
            ..Config::default()
        }
        .validate()
        .is_ok());
    }

    for alpha in [19, 256, -5] {
        let error = Config {
            toast_alpha: alpha,
            ..Config::default()
        }
        .validate()
        .unwrap_err();
        assert_eq!(error, "Toast alpha must be between 20 and 255.");

        let directory = tempdir().unwrap();
        let path = directory.path().join(CONFIG_FILE_NAME);
        let source = format!("toast_alpha = {alpha}\n");
        fs::write(&path, &source).unwrap();
        let loaded = jiggler::config::load_from(&path);
        assert_eq!(loaded.config, Config::default());
        let warning = loaded.warning.as_deref().unwrap();
        assert!(
            warning.contains("Toast alpha must be between 20 and 255."),
            "unexpected warning: {warning}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
}

/// Bare booleans only for `toast_enabled`; strings, ints, and junk are corrupt.
#[test]
fn invalid_toast_enabled_values_are_preserved_and_warned() {
    for value in ["\"true\"", "1", "yes"] {
        let directory = tempdir().unwrap();
        let path = directory.path().join(CONFIG_FILE_NAME);
        let source = format!("toast_enabled = {value}\n");
        fs::write(&path, &source).unwrap();

        let loaded = jiggler::config::load_from(&path);
        assert_eq!(loaded.config, Config::default());
        let warning = loaded.warning.as_deref().unwrap();
        assert!(warning.contains("toast_enabled"), "warning: {warning}");
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }
}

/// Duplicate toast keys are rejected like any other duplicate key.
#[test]
fn duplicate_toast_keys_are_corrupt_and_preserved() {
    for (source, key) in [
        (
            &b"toast_alpha = 178\ntoast_alpha = 90\n"[..],
            "duplicate key \"toast_alpha\"",
        ),
        (
            b"toast_enabled = true\ntoast_enabled = false\n",
            "duplicate key \"toast_enabled\"",
        ),
    ] {
        let directory = tempdir().unwrap();
        let path = directory.path().join(CONFIG_FILE_NAME);
        fs::write(&path, source).unwrap();

        let loaded = jiggler::config::load_from(&path);
        assert_eq!(loaded.config, Config::default());
        let warning = loaded.warning.as_deref().unwrap();
        assert!(warning.contains(key), "warning: {warning}");
        assert_eq!(fs::read(&path).unwrap(), source);
    }
}

/// Toast values support trailing comments and TOML integer spellings.
#[test]
fn toast_values_accept_trailing_comments() {
    let directory = tempdir().unwrap();
    let path = directory.path().join(CONFIG_FILE_NAME);
    let source = b"toast_enabled = false # off\ntoast_alpha = +9_0 # alpha\n";
    fs::write(&path, source).unwrap();

    let loaded = jiggler::config::load_from(&path);
    assert_eq!(loaded.warning, None);
    assert!(!loaded.config.toast_enabled);
    assert_eq!(loaded.config.toast_alpha, 90);
    assert_eq!(fs::read(&path).unwrap(), source);
}
