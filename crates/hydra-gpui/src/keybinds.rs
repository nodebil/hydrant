//! Hydrant's configurable keybinds: the actions in Settings > Hydrant and
//! their `hydrantKeybinds` preference. Keystrokes are matched app-wide in an
//! interceptor before GPUI's own bindings (EditableText binds Ctrl+K, for one),
//! so a shortcut works from text fields too.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use gpui::{App, KeybindingKeystroke, Keystroke, Modifiers, Subscription};
use serde_json::{Map, Value, json};

use crate::services::prefs;

pub const PREF: &str = "hydrantKeybinds";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    FocusSearch,
}

impl Action {
    pub const ALL: [Action; 1] = [Action::FocusSearch];

    pub fn id(self) -> &'static str {
        match self {
            Action::FocusSearch => "focus_search",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Action::FocusSearch => "hydrant.keybind_focus_search",
        }
    }

    pub fn default_keys(self) -> &'static str {
        match self {
            Action::FocusSearch => "ctrl-k",
        }
    }
}

/// Why a shortcut cannot be assigned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    ModifierRequired,
    Reserved,
    Duplicate(Action),
}

/// The shortcut in effect for `action`: its stored override when valid, else
/// its default. Reserved, malformed and duplicate overrides fall back.
pub fn binding(action: Action, prefs: &Map<String, Value>) -> String {
    resolved(prefs)
        .into_iter()
        .find_map(|(other, keys)| (other == action).then_some(keys))
        .unwrap_or_else(|| canonical_default(action))
}

fn canonical_default(action: Action) -> String {
    canonical_shortcut(action.default_keys())
        .unwrap_or_else(|| action.default_keys().to_string())
}

/// A structurally valid in-app shortcut in canonical form (`ctrl-k`). A
/// primary modifier is required so plain typing never triggers an action.
pub fn canonical_shortcut(keys: &str) -> Option<String> {
    parse_shortcut(keys).map(|keystroke| serialize(&keystroke))
}

fn parse_shortcut(keys: &str) -> Option<Keystroke> {
    let keys = keys.trim();
    if keys.is_empty() {
        return None;
    }
    let keystroke = Keystroke::parse(keys).ok()?;
    (has_primary_modifier(&keystroke.modifiers)
        && !keystroke.key.is_empty()
        && !is_modifier_key(&keystroke.key))
    .then_some(keystroke)
}

fn has_primary_modifier(modifiers: &Modifiers) -> bool {
    modifiers.control || modifiers.alt || modifiers.platform
}

pub fn is_modifier_key(key: &str) -> bool {
    matches!(
        key,
        "control"
            | "ctrl"
            | "shift"
            | "alt"
            | "platform"
            | "cmd"
            | "super"
            | "win"
            | "function"
            | "fn"
    )
}

fn serialize(keystroke: &Keystroke) -> String {
    let m = &keystroke.modifiers;
    let mut parts = Vec::new();
    if m.control {
        parts.push("ctrl");
    }
    if m.alt {
        parts.push("alt");
    }
    if m.shift {
        parts.push("shift");
    }
    if m.function {
        parts.push("fn");
    }
    if m.platform {
        parts.push("cmd");
    }
    parts.push(&keystroke.key);
    parts.join("-")
}

fn same_keystroke(a: &Keystroke, b: &Keystroke) -> bool {
    a.modifiers == b.modifiers && a.key == b.key
}

/// Text-editing and app shortcuts an in-app keybind must not override. Ctrl+K
/// is deliberately not reserved: it is the Focus search default.
fn is_reserved(keystroke: &Keystroke) -> bool {
    let matches = |keys: &str| {
        Keystroke::parse(keys)
            .is_ok_and(|reserved| same_keystroke(&reserved, keystroke))
    };
    let common = [
        "secondary-a",
        "secondary-c",
        "secondary-v",
        "secondary-x",
        "secondary-z",
        "secondary-shift-z",
        "secondary-space",
    ];
    if common.iter().any(|keys| matches(keys)) {
        return true;
    }
    let platform: &[&str] = if cfg!(target_os = "macos") {
        &[
            "cmd-backspace",
            "cmd-left",
            "cmd-right",
            "cmd-up",
            "cmd-down",
            "cmd-shift-left",
            "cmd-shift-right",
            "cmd-shift-up",
            "cmd-shift-down",
            "alt-backspace",
            "alt-delete",
            "alt-left",
            "alt-right",
            "alt-shift-left",
            "alt-shift-right",
        ]
    } else {
        &[
            "ctrl-backspace",
            "ctrl-delete",
            "ctrl-shift-backspace",
            "ctrl-shift-delete",
            "ctrl-home",
            "ctrl-end",
            "ctrl-shift-home",
            "ctrl-shift-end",
            "ctrl-left",
            "ctrl-right",
            "ctrl-shift-left",
            "ctrl-shift-right",
        ]
    };
    platform.iter().any(|keys| matches(keys))
}

/// The stored form of a key press, e.g. `ctrl-k`; None for a modifier alone
/// or a key without a primary modifier.
pub fn shortcut_from_key(key: &str, modifiers: Modifiers) -> Option<String> {
    let key = key.to_ascii_lowercase();
    if key.is_empty() || is_modifier_key(&key) || !has_primary_modifier(&modifiers) {
        return None;
    }
    let mut parts = Vec::new();
    if modifiers.control {
        parts.push("ctrl");
    }
    if modifiers.alt {
        parts.push("alt");
    }
    if modifiers.shift {
        parts.push("shift");
    }
    if modifiers.function {
        parts.push("fn");
    }
    if modifiers.platform {
        parts.push("cmd");
    }
    parts.push(&key);
    canonical_shortcut(&parts.join("-"))
}

/// A shortcut's display label: `Ctrl + K`.
pub fn format(keys: &str) -> String {
    let Ok(keystroke) = Keystroke::parse(keys.trim()) else {
        return keys.to_string();
    };
    let m = &keystroke.modifiers;
    let mut parts = Vec::new();
    if m.control {
        parts.push("Ctrl".to_string());
    }
    if m.alt {
        parts.push("Alt".to_string());
    }
    if m.shift {
        parts.push("Shift".to_string());
    }
    if m.function {
        parts.push("Fn".to_string());
    }
    if m.platform {
        parts.push(platform_name().to_string());
    }
    parts.push(format_key(&keystroke.key));
    parts.join(" + ")
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Cmd"
    } else if cfg!(windows) {
        "Win"
    } else {
        "Super"
    }
}

fn format_key(key: &str) -> String {
    match key {
        "space" => "Space".into(),
        "escape" => "Esc".into(),
        "enter" => "Enter".into(),
        "tab" => "Tab".into(),
        "backspace" => "Backspace".into(),
        "delete" => "Delete".into(),
        "insert" => "Insert".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" => "Page Up".into(),
        "pagedown" => "Page Down".into(),
        "up" => "Up".into(),
        "down" => "Down".into(),
        "left" => "Left".into(),
        "right" => "Right".into(),
        "scrolllock" => "Scroll Lock".into(),
        "pause" => "Pause".into(),
        "printscreen" | "print" | "snapshot" => "Print Screen".into(),
        k if k.starts_with('f') && k.len() > 1 && k[1..].chars().all(|c| c.is_ascii_digit()) => {
            k.to_ascii_uppercase()
        }
        k => {
            let mut chars = k.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    }
}

fn stored_binding(action: Action, prefs: &Map<String, Value>) -> Option<String> {
    let keys = prefs
        .get(PREF)?
        .as_object()?
        .get(action.id())?
        .as_str()?
        .trim();
    let keystroke = parse_shortcut(keys)?;
    (!is_reserved(&keystroke)).then(|| serialize(&keystroke))
}

/// The bindings actually in effect: stored overrides that are valid and
/// unreserved, else defaults; later actions never share a shortcut.
fn resolved(prefs: &Map<String, Value>) -> Vec<(Action, String)> {
    let mut used: Vec<Keystroke> = Vec::new();
    let mut bindings = Vec::new();
    for action in Action::ALL {
        let candidates = stored_binding(action, prefs)
            .into_iter()
            .chain(std::iter::once(action.default_keys().to_string()));
        for keys in candidates {
            let Some(keystroke) = parse_shortcut(&keys) else {
                continue;
            };
            if is_reserved(&keystroke)
                || used
                    .iter()
                    .any(|other| same_keystroke(other, &keystroke))
            {
                continue;
            }
            used.push(keystroke.clone());
            bindings.push((action, serialize(&keystroke)));
            break;
        }
    }
    bindings
}

fn first_conflict(keystroke: &Keystroke, existing: &[(Action, Keystroke)]) -> Option<Action> {
    existing
        .iter()
        .find(|(_, keys)| same_keystroke(keys, keystroke))
        .map(|(action, _)| *action)
}

/// Checks a shortcut for `action` and returns its canonical form.
pub fn validate(
    action: Action,
    keys: &str,
    prefs: &Map<String, Value>,
) -> Result<String, Invalid> {
    let Some(keystroke) = parse_shortcut(keys) else {
        return Err(Invalid::ModifierRequired);
    };
    if is_reserved(&keystroke) {
        return Err(Invalid::Reserved);
    }
    let existing: Vec<(Action, Keystroke)> = resolved(prefs)
        .into_iter()
        .filter(|(other, _)| *other != action)
        .filter_map(|(other, keys)| parse_shortcut(&keys).map(|keys| (other, keys)))
        .collect();
    if let Some(other) = first_conflict(&keystroke, &existing) {
        return Err(Invalid::Duplicate(other));
    }
    Ok(serialize(&keystroke))
}

/// Saves a shortcut (or removes the override when it is the default).
pub fn set_binding(action: Action, keys: &str, cx: &mut App) -> Result<(), Invalid> {
    let stored = prefs::get();
    let keys = validate(action, keys, &stored)?;
    let mut map = stored
        .get(PREF)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if keys == canonical_default(action) {
        map.remove(action.id());
    } else {
        map.insert(action.id().to_string(), json!(keys));
    }
    if map.is_empty() {
        prefs::remove(&[PREF], cx);
    } else {
        prefs::update(Map::from_iter([(PREF.to_string(), Value::Object(map))]), cx);
    }
    Ok(())
}

static CACHE: RwLock<Option<(u64, Arc<Vec<(Action, KeybindingKeystroke)>>)>> = RwLock::new(None);
static RECORDING: AtomicBool = AtomicBool::new(false);
thread_local! {
    static SUBSCRIPTION: RefCell<Option<Subscription>> = const { RefCell::new(None) };
}

/// While a shortcut is being recorded in settings its action stays off, and
/// the setting panel handles the key itself.
pub fn set_recording(recording: bool) {
    RECORDING.store(recording, Ordering::Relaxed);
}

fn configured() -> Arc<Vec<(Action, KeybindingKeystroke)>> {
    let revision = prefs::revision();
    if let Ok(cache) = CACHE.read()
        && let Some((cached, bindings)) = cache.as_ref()
        && *cached == revision
    {
        return bindings.clone();
    }
    let stored = prefs::get();
    let bindings: Vec<(Action, KeybindingKeystroke)> = resolved(&stored)
        .into_iter()
        .filter_map(|(action, keys)| {
            parse_shortcut(&keys)
                .map(|keys| (action, KeybindingKeystroke::from_keystroke(keys)))
        })
        .collect();
    let bindings = Arc::new(bindings);
    if let Ok(mut cache) = CACHE.write() {
        *cache = Some((revision, bindings.clone()));
    }
    bindings
}

pub fn install(cx: &mut App) {
    let subscription = cx.intercept_keystrokes(|event, window, cx| {
        if RECORDING.load(Ordering::Relaxed) {
            return;
        }
        for (action, keys) in configured().iter() {
            if !event.keystroke.should_match(keys) {
                continue;
            }
            match action {
                Action::FocusSearch => {
                    if crate::search::focus(window, cx) {
                        cx.stop_propagation();
                    }
                }
            }
            break;
        }
    });
    SUBSCRIPTION.with(|slot| *slot.borrow_mut() = Some(subscription));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefs_with(value: Value) -> Map<String, Value> {
        Map::from_iter([(PREF.to_string(), value)])
    }

    fn copy_shortcut() -> &'static str {
        if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        }
    }

    #[test]
    fn default_binding_is_ctrl_k() {
        assert_eq!(binding(Action::FocusSearch, &Map::new()), "ctrl-k");
        assert_eq!(format("ctrl-k"), "Ctrl + K");
    }

    #[test]
    fn stored_binding_is_canonical_and_invalid_falls_back() {
        let stored = prefs_with(json!({ "focus_search": " ALT-f " }));
        assert_eq!(binding(Action::FocusSearch, &stored), "alt-f");
        assert_eq!(
            binding(
                Action::FocusSearch,
                &prefs_with(json!({ "focus_search": "SHIFT-ctrl-k" }))
            ),
            "ctrl-shift-k"
        );
        assert_eq!(
            binding(
                Action::FocusSearch,
                &prefs_with(json!({ "focus_search": " ctrl-k " }))
            ),
            "ctrl-k"
        );
        assert_eq!(
            binding(
                Action::FocusSearch,
                &prefs_with(json!({ "focus_search": "k" }))
            ),
            "ctrl-k"
        );
        assert_eq!(
            binding(
                Action::FocusSearch,
                &prefs_with(json!({ "focus_search": "nope-bad" }))
            ),
            "ctrl-k"
        );
        assert_eq!(
            binding(
                Action::FocusSearch,
                &prefs_with(json!({ "focus_search": copy_shortcut() }))
            ),
            "ctrl-k"
        );
        assert_eq!(
            binding(Action::FocusSearch, &prefs_with(json!({}))),
            "ctrl-k"
        );
    }

    #[test]
    fn validation_rejects_modifierless_reserved_and_duplicate_shortcuts() {
        let default = Map::new();
        assert_eq!(
            validate(Action::FocusSearch, "k", &default),
            Err(Invalid::ModifierRequired)
        );
        assert_eq!(
            validate(Action::FocusSearch, "control", &default),
            Err(Invalid::ModifierRequired)
        );
        assert_eq!(
            validate(Action::FocusSearch, copy_shortcut(), &default),
            Err(Invalid::Reserved)
        );
        assert_eq!(
            validate(Action::FocusSearch, "alt-f", &default),
            Ok("alt-f".to_string())
        );
        assert_eq!(
            validate(Action::FocusSearch, "ctrl-k", &default),
            Ok("ctrl-k".to_string())
        );

        let alt_f = parse_shortcut("alt-f").unwrap();
        let existing = [(Action::FocusSearch, alt_f.clone())];
        assert_eq!(
            first_conflict(&alt_f, &existing),
            Some(Action::FocusSearch)
        );
        let ctrl_k = parse_shortcut("ctrl-k").unwrap();
        assert_eq!(first_conflict(&ctrl_k, &existing), None);
    }

    #[test]
    fn matching_requires_exact_modifiers_and_key() {
        let configured = parse_shortcut("ctrl-k").unwrap();
        let target = KeybindingKeystroke::from_keystroke(configured);
        assert!(Keystroke::parse("ctrl-k").unwrap().should_match(&target));
        assert!(
            !Keystroke::parse("ctrl-shift-k")
                .unwrap()
                .should_match(&target)
        );
        assert!(!Keystroke::parse("alt-k").unwrap().should_match(&target));
        assert!(!Keystroke::parse("k").unwrap().should_match(&target));
    }

    #[test]
    fn recorded_shortcut_needs_a_primary_modifier() {
        let mut m = Modifiers::none();
        assert!(shortcut_from_key("k", m).is_none());
        m.control = true;
        assert_eq!(shortcut_from_key("K", m).as_deref(), Some("ctrl-k"));
        assert!(shortcut_from_key("control", m).is_none());

        let mut alt = Modifiers::none();
        alt.alt = true;
        alt.shift = true;
        assert_eq!(
            shortcut_from_key("space", alt).as_deref(),
            Some("alt-shift-space")
        );
        assert_eq!(format("alt-shift-space"), "Alt + Shift + Space");

        let mut platform = Modifiers::none();
        platform.platform = true;
        assert_eq!(shortcut_from_key("f", platform).as_deref(), Some("cmd-f"));
    }
}
