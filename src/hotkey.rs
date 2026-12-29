//! Global-shortcut text parsing, canonical formatting, and validation.
//!
//! This module is intentionally free of Win32 calls (only `const` virtual-key and
//! modifier values are imported) so every rule is unit-testable without a keyboard.

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VIRTUAL_KEY, VK_0, VK_A, VK_ADD,
    VK_BACK, VK_CONTROL, VK_DECIMAL, VK_DELETE, VK_DIVIDE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1,
    VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_MULTIPLY,
    VK_NEXT, VK_NUMPAD0, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN,
    VK_SHIFT, VK_SPACE, VK_SUBTRACT, VK_TAB, VK_UP,
};

/// Mask of every modifier bit this app accepts (excludes `MOD_NOREPEAT`).
pub const MODIFIER_MASK: u32 = MOD_ALT | MOD_CONTROL | MOD_SHIFT | MOD_WIN;

/// Canonical modifier names in the fixed output order: Ctrl, Alt, Shift, Win.
const MODIFIER_ORDER: [(u32, &str); 4] = [
    (MOD_CONTROL, "Ctrl"),
    (MOD_ALT, "Alt"),
    (MOD_SHIFT, "Shift"),
    (MOD_WIN, "Win"),
];

/// A validated global shortcut, or the explicit "no shortcut" state.
///
/// The enum is `Copy` so `Config` keeps `Copy`. Variant fields are public because
/// `tests/config.rs` builds out-of-table values on purpose; `validate()` is the
/// authority for every invariant and is re-checked by `Config::validate` and
/// therefore by `Config::save_to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hotkey {
    /// No global shortcut is registered (`hotkey = ""` in TOML).
    Disabled,
    /// At least one modifier plus exactly one virtual key.
    Bound { modifiers: u32, key: VIRTUAL_KEY },
}

impl Default for Hotkey {
    /// `Ctrl+Alt+J`, the approved first-launch shortcut.
    fn default() -> Self {
        Hotkey::Bound {
            modifiers: MOD_CONTROL | MOD_ALT,
            key: 0x4A, // VK_J
        }
    }
}

/// One row of the supported-key authority table.
///
/// Anything not listed here is rejected, so the table is the single place that
/// decides which keys a shortcut may use.
#[derive(Debug, Clone, Copy)]
struct KeyEntry {
    /// Canonical name produced by `format` and accepted by `key_from_name`.
    name: &'static str,
    /// Extra accepted input spellings; `format` never produces them.
    aliases: &'static [&'static str],
    /// Virtual key handed to `RegisterHotKey`.
    key: VIRTUAL_KEY,
}

/// Number of `A`-`Z` rows, which occupy one contiguous virtual-key range.
const LETTER_COUNT: usize = 26;
/// Number of `0`-`9` rows, which occupy one contiguous virtual-key range.
const DIGIT_COUNT: usize = 10;
/// Number of `F1`-`F24` rows, which occupy one contiguous virtual-key range.
const FUNCTION_COUNT: usize = 24;
/// Number of `NumPad0`-`NumPad9` rows, which occupy one contiguous range.
const NUMPAD_COUNT: usize = 10;
/// Number of individually named navigation, editing, and numeric-keypad rows.
const NAMED_KEY_COUNT: usize = 20;
/// Total rows in the authority table.
const KEY_ENTRY_COUNT: usize =
    LETTER_COUNT + DIGIT_COUNT + FUNCTION_COUNT + NUMPAD_COUNT + NAMED_KEY_COUNT;

/// Canonical letter names in virtual-key order.
const LETTER_NAMES: [&str; LETTER_COUNT] = [
    "A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S",
    "T", "U", "V", "W", "X", "Y", "Z",
];

/// Canonical digit names in virtual-key order.
const DIGIT_NAMES: [&str; DIGIT_COUNT] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];

/// Canonical function-key names in virtual-key order.
const FUNCTION_NAMES: [&str; FUNCTION_COUNT] = [
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14", "F15",
    "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
];

/// Canonical numeric-keypad names in virtual-key order.
const NUMPAD_NAMES: [&str; NUMPAD_COUNT] = [
    "NumPad0", "NumPad1", "NumPad2", "NumPad3", "NumPad4", "NumPad5", "NumPad6", "NumPad7",
    "NumPad8", "NumPad9",
];

/// Named rows that do not form a contiguous virtual-key range.
const NAMED_KEYS: [KeyEntry; NAMED_KEY_COUNT] = [
    KeyEntry {
        name: "Left",
        aliases: &["ArrowLeft"],
        key: VK_LEFT,
    },
    KeyEntry {
        name: "Right",
        aliases: &["ArrowRight"],
        key: VK_RIGHT,
    },
    KeyEntry {
        name: "Up",
        aliases: &["ArrowUp"],
        key: VK_UP,
    },
    KeyEntry {
        name: "Down",
        aliases: &["ArrowDown"],
        key: VK_DOWN,
    },
    KeyEntry {
        name: "Home",
        aliases: &[],
        key: VK_HOME,
    },
    KeyEntry {
        name: "End",
        aliases: &[],
        key: VK_END,
    },
    KeyEntry {
        name: "PageUp",
        aliases: &["PgUp"],
        key: VK_PRIOR,
    },
    KeyEntry {
        name: "PageDown",
        aliases: &["PgDn"],
        key: VK_NEXT,
    },
    KeyEntry {
        name: "Insert",
        aliases: &["Ins"],
        key: VK_INSERT,
    },
    KeyEntry {
        name: "Delete",
        aliases: &["Del"],
        key: VK_DELETE,
    },
    KeyEntry {
        name: "Space",
        aliases: &[],
        key: VK_SPACE,
    },
    KeyEntry {
        name: "Backspace",
        aliases: &[],
        key: VK_BACK,
    },
    KeyEntry {
        name: "Tab",
        aliases: &[],
        key: VK_TAB,
    },
    KeyEntry {
        name: "Enter",
        aliases: &["Return"],
        key: VK_RETURN,
    },
    KeyEntry {
        name: "Escape",
        aliases: &["Esc"],
        key: VK_ESCAPE,
    },
    KeyEntry {
        name: "Multiply",
        aliases: &[],
        key: VK_MULTIPLY,
    },
    KeyEntry {
        name: "Add",
        aliases: &[],
        key: VK_ADD,
    },
    KeyEntry {
        name: "Subtract",
        aliases: &[],
        key: VK_SUBTRACT,
    },
    KeyEntry {
        name: "Decimal",
        aliases: &[],
        key: VK_DECIMAL,
    },
    KeyEntry {
        name: "Divide",
        aliases: &[],
        key: VK_DIVIDE,
    },
];

/// Build the authority table at compile time.
///
/// Letters, digits, function keys, and numeric-keypad keys each occupy one
/// contiguous virtual-key range, so four loops replace ~70 hand-written rows and
/// keep name/VK alignment impossible to get wrong.
const fn build_key_table() -> [KeyEntry; KEY_ENTRY_COUNT] {
    let mut table = [KeyEntry {
        name: "",
        aliases: &[],
        key: 0,
    }; KEY_ENTRY_COUNT];
    let mut index = 0;

    while index < LETTER_COUNT {
        table[index] = KeyEntry {
            name: LETTER_NAMES[index],
            aliases: &[],
            key: VK_A + index as VIRTUAL_KEY,
        };
        index += 1;
    }
    while index < LETTER_COUNT + DIGIT_COUNT {
        let offset = index - LETTER_COUNT;
        table[index] = KeyEntry {
            name: DIGIT_NAMES[offset],
            aliases: &[],
            key: VK_0 + offset as VIRTUAL_KEY,
        };
        index += 1;
    }
    while index < LETTER_COUNT + DIGIT_COUNT + FUNCTION_COUNT {
        let offset = index - LETTER_COUNT - DIGIT_COUNT;
        table[index] = KeyEntry {
            name: FUNCTION_NAMES[offset],
            aliases: &[],
            key: VK_F1 + offset as VIRTUAL_KEY,
        };
        index += 1;
    }
    while index < LETTER_COUNT + DIGIT_COUNT + FUNCTION_COUNT + NUMPAD_COUNT {
        let offset = index - LETTER_COUNT - DIGIT_COUNT - FUNCTION_COUNT;
        table[index] = KeyEntry {
            name: NUMPAD_NAMES[offset],
            aliases: &[],
            key: VK_NUMPAD0 + offset as VIRTUAL_KEY,
        };
        index += 1;
    }

    let mut named = 0;
    while named < NAMED_KEY_COUNT {
        table[index] = NAMED_KEYS[named];
        index += 1;
        named += 1;
    }
    table
}

/// The single authority for supported shortcut keys.
static KEY_TABLE: [KeyEntry; KEY_ENTRY_COUNT] = build_key_table();

impl Hotkey {
    /// Parse user/config text into a validated shortcut.
    ///
    /// The whole input and every `+`-separated token are trimmed with `str::trim`
    /// (Unicode whitespace), and tokens are matched with `eq_ignore_ascii_case`,
    /// so comparison is ASCII case-insensitive only. An empty or whitespace-only
    /// string is `Hotkey::Disabled`; every other input must be
    /// `Modifier(+Modifier)*+Key` with at least one modifier.
    pub fn parse(text: &str) -> Result<Hotkey, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(Hotkey::Disabled);
        }

        let tokens: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        // `+` is never a key name, so an empty token is always a typo.
        if tokens.iter().any(|token| token.is_empty()) {
            return Err("Shortcut has an empty part.".to_owned());
        }

        let mut modifiers = 0u32;
        let mut key: Option<VIRTUAL_KEY> = None;
        // Tracks the most recent modifier so an all-modifier input can be reported
        // as "modifier used as the key" rather than as a missing key.
        let mut last_modifier = "";

        for token in tokens {
            if let Some(bit) = Self::modifier_from_name(token) {
                if key.is_some() {
                    // The key position is already filled, so this modifier sits in
                    // or after it and cannot be part of the shortcut.
                    return Err(format!(
                        "Shortcut cannot use {} as the key.",
                        modifier_name(bit)
                    ));
                }
                if modifiers & bit != 0 {
                    return Err(format!(
                        "Shortcut repeats the {} modifier.",
                        modifier_name(bit)
                    ));
                }
                modifiers |= bit;
                last_modifier = modifier_name(bit);
            } else if let Some(candidate) = Self::key_from_name(token) {
                if key.is_some() {
                    return Err("Shortcut must use exactly one key.".to_owned());
                }
                key = Some(candidate);
            } else {
                return Err(format!("Shortcut key \"{token}\" is not supported."));
            }
        }

        // `key` is `None` only when every token was a modifier: an unknown token
        // and a second key both return earlier, and an empty token list cannot
        // happen for non-empty trimmed text. `last_modifier` therefore names the
        // modifier that was misused as the key.
        let key = key.ok_or_else(|| format!("Shortcut cannot use {last_modifier} as the key."))?;
        Self::bound(modifiers, key)
    }

    /// Build a shortcut from explicit parts, applying the same rules as `parse`.
    pub fn bound(modifiers: u32, key: VIRTUAL_KEY) -> Result<Hotkey, String> {
        let hotkey = Hotkey::Bound { modifiers, key };
        hotkey.validate()?;
        Ok(hotkey)
    }

    /// Build a shortcut from a captured key press.
    ///
    /// `modifiers` is the `MOD_*` mask read from `GetKeyState`. Rejects modifier
    /// virtual keys, keys outside the supported table, and an empty mask.
    pub fn from_capture(modifiers: u32, key: VIRTUAL_KEY) -> Result<Hotkey, String> {
        // Capture and construction share one rule set so the dialog can never
        // produce a value that `parse` would reject.
        Self::bound(modifiers, key)
    }

    /// Canonical display/config text: `Ctrl+Alt+J`, or `""` when disabled.
    pub fn format(&self) -> String {
        match self {
            Hotkey::Disabled => String::new(),
            Hotkey::Bound { modifiers, key } => {
                let mut text = String::new();
                for (bit, name) in MODIFIER_ORDER {
                    if modifiers & bit != 0 {
                        text.push_str(name);
                        text.push('+');
                    }
                }
                // `validate` guarantees a table hit; defaulting avoids a panic if
                // a caller ever constructs `Bound` directly.
                text.push_str(Self::key_name(*key).unwrap_or_default());
                text
            }
        }
    }

    /// Registration arguments: `(modifiers | MOD_NOREPEAT, key)`, or `None` when disabled.
    pub fn registration(&self) -> Option<(u32, VIRTUAL_KEY)> {
        match self {
            Hotkey::Disabled => None,
            // `MOD_NOREPEAT` makes holding the combination toggle exactly once.
            Hotkey::Bound { modifiers, key } => Some((*modifiers | MOD_NOREPEAT, *key)),
        }
    }

    /// Re-check the invariants. Cheap; used by `Config::validate` as defense in depth.
    pub fn validate(&self) -> Result<(), String> {
        let Hotkey::Bound { modifiers, key } = self else {
            return Ok(());
        };
        if modifiers & !MODIFIER_MASK != 0 {
            return Err("Shortcut uses an unsupported modifier.".to_owned());
        }
        if *modifiers == 0 {
            return Err("Shortcut must include Ctrl, Alt, Shift, or Win.".to_owned());
        }
        if let Some(name) = Self::modifier_key_name(*key) {
            return Err(format!("Shortcut cannot use {name} as the key."));
        }
        if Self::key_name(*key).is_none() {
            return Err("That key cannot be used as a shortcut.".to_owned());
        }
        Ok(())
    }

    /// `true` for `Hotkey::Disabled`.
    pub fn is_disabled(&self) -> bool {
        matches!(self, Hotkey::Disabled)
    }

    /// Canonical name for a supported virtual key.
    pub fn key_name(key: VIRTUAL_KEY) -> Option<&'static str> {
        KEY_TABLE
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.name)
    }

    /// Virtual key for a supported name (case-insensitive, alias-aware).
    pub fn key_from_name(name: &str) -> Option<VIRTUAL_KEY> {
        for entry in KEY_TABLE.iter() {
            if name.eq_ignore_ascii_case(entry.name) {
                return Some(entry.key);
            }
            for alias in entry.aliases.iter() {
                if name.eq_ignore_ascii_case(alias) {
                    return Some(entry.key);
                }
            }
        }
        None
    }

    /// `MOD_*` bit for a modifier token (case-insensitive, alias-aware).
    pub fn modifier_from_name(name: &str) -> Option<u32> {
        if name.eq_ignore_ascii_case("ctrl") || name.eq_ignore_ascii_case("control") {
            Some(MOD_CONTROL)
        } else if name.eq_ignore_ascii_case("alt") {
            Some(MOD_ALT)
        } else if name.eq_ignore_ascii_case("shift") {
            Some(MOD_SHIFT)
        } else if name.eq_ignore_ascii_case("win") || name.eq_ignore_ascii_case("windows") {
            Some(MOD_WIN)
        } else {
            None
        }
    }

    /// `true` when `key` is a modifier virtual key (Shift/Ctrl/Alt/Win, left or right).
    pub fn is_modifier_key(key: VIRTUAL_KEY) -> bool {
        Self::modifier_key_name(key).is_some()
    }

    /// Canonical modifier name for a modifier virtual key.
    ///
    /// Left and right variants collapse into the single `MOD_*` name the user sees.
    fn modifier_key_name(key: VIRTUAL_KEY) -> Option<&'static str> {
        match key {
            VK_SHIFT | VK_LSHIFT | VK_RSHIFT => Some("Shift"),
            VK_CONTROL | VK_LCONTROL | VK_RCONTROL => Some("Ctrl"),
            VK_MENU | VK_LMENU | VK_RMENU => Some("Alt"),
            VK_LWIN | VK_RWIN => Some("Win"),
            _ => None,
        }
    }
}

/// Canonical display name for one accepted `MOD_*` bit.
fn modifier_name(bit: u32) -> &'static str {
    MODIFIER_ORDER
        .iter()
        .find(|(candidate, _)| *candidate == bit)
        .map(|(_, name)| *name)
        .unwrap_or("modifier")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_0, VK_9, VK_A, VK_CONTROL,
        VK_F1, VK_F24, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NUMPAD0, VK_NUMPAD9,
        VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_SNAPSHOT, VK_Z,
    };

    /// The approved default must be exactly `Ctrl+Alt+J` and register with `MOD_NOREPEAT`.
    #[test]
    fn default_is_ctrl_alt_j() {
        assert_eq!(Hotkey::default().format(), "Ctrl+Alt+J");
        assert_eq!(
            Hotkey::default().registration(),
            Some((MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 0x4A))
        );
        assert!(!Hotkey::default().is_disabled());
    }

    /// Canonical text, aliases, and loose spacing all parse to the same shortcut.
    #[test]
    fn parses_canonical_and_aliases() {
        for text in [
            "Ctrl+Alt+J",
            "control+alt+j",
            "CTRL + ALT + J",
            "  ctrl+alt+j  ",
        ] {
            assert_eq!(
                Hotkey::parse(text).unwrap(),
                Hotkey::Bound {
                    modifiers: MOD_CONTROL | MOD_ALT,
                    key: 0x4A
                },
                "unexpected parse for {text:?}"
            );
        }
        // `win` and `windows` are aliases of the same bit, so each spelling alone
        // resolves; combining both is a duplicate-modifier error (see
        // `rejects_duplicate_modifier`), matching the `Ctrl+Ctrl+J` TOML rule.
        for text in ["win+shift+f5", "windows+shift+f5"] {
            assert_eq!(
                Hotkey::parse(text).unwrap(),
                Hotkey::Bound {
                    modifiers: MOD_WIN | MOD_SHIFT,
                    key: 0x74
                },
                "unexpected parse for {text:?}"
            );
        }
    }

    /// Modifier order in the input is free; canonical output order is fixed.
    #[test]
    fn normalizes_modifier_order() {
        assert_eq!(
            Hotkey::parse("alt+shift+ctrl+win+j").unwrap().format(),
            "Ctrl+Alt+Shift+Win+J"
        );
    }

    /// An empty or whitespace-only value means "no shortcut at all".
    #[test]
    fn empty_text_is_disabled() {
        for text in ["", "   ", "\t "] {
            assert_eq!(Hotkey::parse(text).unwrap(), Hotkey::Disabled);
            assert_eq!(Hotkey::parse(text).unwrap().registration(), None);
            assert_eq!(Hotkey::parse(text).unwrap().format(), "");
            assert!(Hotkey::parse(text).unwrap().is_disabled());
        }
    }

    /// A bare key without any modifier is rejected with the modifier rule.
    #[test]
    fn rejects_bare_key() {
        for text in ["J", "F5", "Space"] {
            let error = Hotkey::parse(text).unwrap_err();
            assert!(
                error.contains("must include"),
                "unexpected error for {text:?}: {error}"
            );
        }
    }

    /// Every malformed shape the grammar rejects must produce an error.
    #[test]
    fn rejects_malformed_text() {
        for text in [
            "Ctrl",
            "Ctrl+Ctrl+J",
            "Ctrl+",
            "+J",
            "Ctrl++J",
            "Ctrl+J+K",
            "Ctrl+Foo",
            "Ctrl+Alt",
            "J+K",
        ] {
            assert!(Hotkey::parse(text).is_err(), "expected error for {text:?}");
        }
    }

    /// A modifier name in the key position is rejected.
    #[test]
    fn rejects_modifier_as_key() {
        for text in ["Ctrl+Shift", "Ctrl+Alt+Win"] {
            assert!(Hotkey::parse(text).is_err(), "expected error for {text:?}");
        }
        let error = Hotkey::parse("Ctrl+Shift").unwrap_err();
        assert!(error.contains("as the key"), "unexpected error: {error}");
    }

    /// Duplicate modifiers are rejected by name.
    #[test]
    fn rejects_duplicate_modifier() {
        let error = Hotkey::parse("Ctrl+Ctrl+J").unwrap_err();
        assert!(error.contains("repeats"), "unexpected error: {error}");
        assert!(error.contains("Ctrl"), "unexpected error: {error}");
    }

    /// The key table is the authority: every row round-trips through parse/format.
    #[test]
    fn key_table_round_trips() {
        for entry in KEY_TABLE.iter() {
            assert_eq!(Hotkey::key_from_name(entry.name), Some(entry.key));
            assert_eq!(Hotkey::key_name(entry.key), Some(entry.name));
            for alias in entry.aliases.iter() {
                assert_eq!(
                    Hotkey::key_from_name(alias),
                    Some(entry.key),
                    "alias {alias:?} must resolve"
                );
            }
            let text = format!("Ctrl+{}", entry.name);
            let parsed = Hotkey::parse(&text).unwrap();
            assert_eq!(parsed.format(), text, "round trip failed for {text:?}");
        }
    }

    /// Names and virtual keys must be unique so `format` is deterministic.
    #[test]
    fn key_table_has_unique_names_and_keys() {
        for (index, entry) in KEY_TABLE.iter().enumerate() {
            for other in KEY_TABLE.iter().skip(index + 1) {
                assert!(
                    !entry.name.eq_ignore_ascii_case(other.name),
                    "duplicate name {:?}",
                    entry.name
                );
                assert_ne!(entry.key, other.key, "duplicate key for {:?}", entry.name);
            }
        }
    }

    /// Letters, digits, and function keys must all be present and reachable by name.
    #[test]
    fn letters_digits_and_function_keys_are_supported() {
        for key in VK_A..=VK_Z {
            assert!(Hotkey::key_name(key).is_some());
        }
        for key in VK_0..=VK_9 {
            assert!(Hotkey::key_name(key).is_some());
        }
        for key in VK_F1..=VK_F24 {
            assert!(Hotkey::key_name(key).is_some());
        }
        for key in VK_NUMPAD0..=VK_NUMPAD9 {
            assert!(Hotkey::key_name(key).is_some());
        }
        assert_eq!(Hotkey::key_name(0x4A), Some("J"));
        assert_eq!(Hotkey::key_from_name("f24"), Some(VK_F24));
        assert_eq!(Hotkey::key_from_name("NUMPAD3"), Some(0x63));
    }

    /// Modifier virtual keys are never usable as the shortcut key.
    #[test]
    fn modifier_keys_are_rejected() {
        for key in [
            VK_SHIFT,
            VK_CONTROL,
            VK_MENU,
            VK_LSHIFT,
            VK_RSHIFT,
            VK_LCONTROL,
            VK_RCONTROL,
            VK_LMENU,
            VK_RMENU,
            VK_LWIN,
            VK_RWIN,
        ] {
            assert!(Hotkey::is_modifier_key(key), "{key:#x} is a modifier");
            assert!(Hotkey::key_name(key).is_none());
        }
        assert!(!Hotkey::is_modifier_key(0x4A));
    }

    /// `from_capture` applies the same rules as text parsing.
    #[test]
    fn from_capture_rejects_bad_input() {
        assert!(Hotkey::from_capture(MOD_CONTROL, VK_LCONTROL).is_err());
        assert!(Hotkey::from_capture(MOD_CONTROL, VK_SNAPSHOT).is_err());
        assert!(Hotkey::from_capture(0, 0x4A).is_err());
        assert!(Hotkey::from_capture(MOD_CONTROL | 0x8000_0000, 0x4A).is_err());
    }

    /// A known captured combination becomes canonical text.
    #[test]
    fn from_capture_accepts_known_combo() {
        let hotkey = Hotkey::from_capture(MOD_CONTROL | MOD_ALT, 0x4A).unwrap();
        assert_eq!(hotkey.format(), "Ctrl+Alt+J");
        assert!(hotkey.validate().is_ok());
    }

    /// `bound` shares the `from_capture` rules and keeps every modifier bit.
    #[test]
    fn bound_validates_and_formats() {
        let hotkey = Hotkey::bound(MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_WIN, 0x4A).unwrap();
        assert_eq!(hotkey.format(), "Ctrl+Alt+Shift+Win+J");
        assert!(Hotkey::bound(0, 0x4A).is_err());
        assert!(Hotkey::bound(MOD_CONTROL, VK_LWIN).is_err());
    }

    /// `validate` re-checks invariants for values built in code.
    #[test]
    fn validate_rejects_out_of_table_values() {
        assert!(Hotkey::Disabled.validate().is_ok());
        assert!(Hotkey::Bound {
            modifiers: MOD_CONTROL,
            key: VK_SNAPSHOT
        }
        .validate()
        .is_err());
        assert!(Hotkey::Bound {
            modifiers: 0,
            key: 0x4A
        }
        .validate()
        .is_err());
        assert!(Hotkey::Bound {
            modifiers: MOD_CONTROL | 0x8000_0000,
            key: 0x4A
        }
        .validate()
        .is_err());
    }

    /// `MODIFIER_MASK` covers exactly the accepted bits and excludes `MOD_NOREPEAT`.
    #[test]
    fn modifier_mask_excludes_norepeat() {
        assert_eq!(MODIFIER_MASK, MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_WIN);
        assert_eq!(MODIFIER_MASK & MOD_NOREPEAT, 0);
    }

    /// Format/parse round-trips: canonical text is a fixed point, and the
    /// disabled form (`""`) round-trips distinctly from any bound combo.
    #[test]
    fn format_parse_round_trips() {
        for text in ["Ctrl+Alt+J", "Ctrl+Shift+F5", "Win+0"] {
            let hotkey = Hotkey::parse(text).unwrap();
            assert_eq!(hotkey.format(), text);
            assert_eq!(Hotkey::parse(&hotkey.format()).unwrap(), hotkey);
        }
        let disabled = Hotkey::parse("").unwrap();
        assert_eq!(disabled, Hotkey::Disabled);
        assert_eq!(disabled.format(), "");
        assert_eq!(Hotkey::parse(&disabled.format()).unwrap(), disabled);
    }

    /// Every Config encodes and parses back to itself (hand-parser property,
    /// replacing the old serde round-trip), including the disabled form.
    #[test]
    fn config_text_round_trips_every_config() {
        use crate::config::{encode_config, parse_config_text};
        for config in [
            Config::default(),
            Config {
                interval_ms: 250,
                move_x: 0,
                move_y: 100,
                hotkey: Hotkey::Disabled,
                ..Config::default()
            },
        ] {
            let text = encode_config(&config);
            assert_eq!(parse_config_text(&text).unwrap(), config);
        }
        let text = encode_config(&Config::default());
        assert!(
            text.contains("\nhotkey = \"Ctrl+Alt+J\"\n"),
            "unexpected text: {text:?}"
        );
        assert!(text.ends_with("toast_alpha = 178\n"), "{text:?}");
        let disabled = Config {
            hotkey: Hotkey::Disabled,
            ..Config::default()
        };
        assert!(
            encode_config(&disabled).contains("\nhotkey = \"\"\n"),
            "unexpected text: {}",
            encode_config(&disabled)
        );
    }

    /// A rejected shortcut is a parse error so `load_from` falls back safely.
    #[test]
    fn parse_rejects_bad_text() {
        let error = Hotkey::parse("J").unwrap_err();
        assert!(error.contains("must include"), "unexpected error: {error}");
        assert_eq!(
            crate::config::parse_config_text("hotkey = \"J\"\n").unwrap_err(),
            error
        );
        assert!(crate::config::parse_config_text("hotkey = \"Ctrl+Alt+J\"\n").is_ok());
        assert!(crate::config::parse_config_text("hotkey = \"\"\n").is_ok());
    }
}
