use jiggler::config::{Config, CONFIG_FILE_NAME};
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
        },
        Config {
            interval_ms: 300_000,
            move_x: 100,
            move_y: 0,
        },
        Config {
            interval_ms: 1_000,
            move_x: 0,
            move_y: 0,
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
    };
    first.save_to(&path).unwrap();
    assert_eq!(jiggler::config::load_from(&path).config, first);

    let second = Config {
        interval_ms: 2_000,
        move_x: 8,
        move_y: 1,
    };
    second.save_to(&path).unwrap();
    assert_eq!(jiggler::config::load_from(&path).config, second);
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 3);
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
