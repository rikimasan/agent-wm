use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState},
    input::{
        keyboard::{FilterResult, Keycode, Keysym},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    utils::SERIAL_COUNTER,
};

use std::time::Duration;

use crate::state::{
    shortcuts::{self, DesktopKey},
    State,
};

/// Where a key event went.
pub(crate) enum KeyOutcome {
    /// To the focused window.
    ToApp,
    /// The desktop kept it; a press it acted on carries what it did.
    Kept(Option<serde_json::Value>),
}

const CTRL: u32 = 29;
const SHIFT: u32 = 42;
const ALT: u32 = 56;
const SUPER: u32 = 125;

#[derive(Clone, Copy, Default, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

impl Button {
    fn code(self) -> u32 {
        match self {
            Self::Left => 0x110,
            Self::Right => 0x111,
            Self::Middle => 0x112,
        }
    }
}

impl State {
    pub(crate) fn move_pointer(&mut self, x: f64, y: f64) {
        let focus = self
            .hit_test(x, y)
            .map(|hit| (hit.surface, hit.origin.to_f64()));
        let pointer = self.pointer.clone();
        pointer.motion(
            self,
            focus,
            &MotionEvent {
                location: (x, y).into(),
                serial: SERIAL_COUNTER.next_serial(),
                time: self.time(),
            },
        );
        pointer.frame(self);
        self.update_viewer_cursor(x, y);
    }

    fn pointer_button(&mut self, button: Button, state: ButtonState) {
        let pointer = self.pointer.clone();
        pointer.button(
            self,
            &ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: self.time(),
                button: button.code(),
                state,
            },
        );
        pointer.frame(self);
        self.flush_input();
    }

    fn begin_press(&mut self, x: f64, y: f64) {
        self.move_pointer(x, y);
        if !self.pointer.is_grabbed() || self.has_popup_grab() {
            if let Some(hit) = self.hit_test(x, y) {
                self.focus_mapped(hit.window_id);
                self.move_pointer(x, y);
            }
        }
    }

    /// Press (or release) named modifiers ("ctrl", "shift", "alt", "super") around a pointer action.
    pub(crate) fn hold_modifiers(&mut self, names: &[String], pressed: bool) -> Result<(), String> {
        let mut codes = Vec::new();
        for n in names {
            codes.push(match n.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => CTRL,
                "shift" => SHIFT,
                "alt" => ALT,
                "super" | "meta" => SUPER,
                other => return Err(format!("unknown modifier {other:?}")),
            });
        }
        if !pressed {
            codes.reverse();
        }
        for c in codes {
            self.key_event(c, if pressed { KeyState::Pressed } else { KeyState::Released }).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn click(&mut self, x: f64, y: f64, button: Button, count: u16) {
        self.begin_press(x, y);
        for _ in 0..count {
            self.pointer_button(button, ButtonState::Pressed);
            self.pointer_button(button, ButtonState::Released);
        }
        self.move_pointer(x, y);
    }

    pub(crate) fn drag(&mut self, from: (f64, f64), to: (f64, f64), steps: u16, button: Button) {
        self.begin_press(from.0, from.1);
        self.pointer_button(button, ButtonState::Pressed);
        for step in 1..=steps {
            let fraction = f64::from(step) / f64::from(steps);
            self.move_pointer(
                from.0 * (1.0 - fraction) + to.0 * fraction,
                from.1 * (1.0 - fraction) + to.1 * fraction,
            );
        }
        self.pointer_button(button, ButtonState::Released);
        self.move_pointer(to.0, to.1);
    }

    pub(crate) fn scroll(&mut self, x: f64, y: f64, dx: f64, dy: f64) {
        self.move_pointer(x, y);
        let pointer = self.pointer.clone();
        let frame = AxisFrame::new(self.time())
            .source(AxisSource::Continuous)
            .value(Axis::Horizontal, dx)
            .value(Axis::Vertical, dy);
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// One key going down or up, from anyone: an agent's planned keystrokes or a viewer's
    /// keyboard. The desktop keeps its own shortcuts here and nowhere else; everything else
    /// goes to the focused window.
    pub(crate) fn key_event(&mut self, evdev: u32, state: KeyState) -> crate::Result<KeyOutcome> {
        let pressed = state == KeyState::Pressed;
        let release_kept = !pressed && self.kept_keys.remove(&evdev);
        let kept = self.keyboard.clone().input(
            self,
            Keycode::new(evdev + 8),
            state,
            SERIAL_COUNTER.next_serial(),
            self.time(),
            |state, modifiers, handle| {
                if !pressed {
                    return if release_kept { FilterResult::Intercept(None) } else { FilterResult::Forward };
                }
                let key = handle.raw_syms().first().copied().unwrap_or(Keysym::NoSymbol);
                let desktop = shortcuts::desktop_key(state.showing(), modifiers, key, handle.modified_sym());
                // A run of Alt+Tab lasts until some other key is pressed.
                if !key.is_modifier_key() && !matches!(desktop, Some(DesktopKey::CycleWindows(_))) {
                    state.end_window_cycle();
                }
                desktop.map_or(FilterResult::Forward, |key| FilterResult::Intercept(Some(key)))
            },
        );
        Ok(match kept {
            None => KeyOutcome::ToApp,
            Some(None) => KeyOutcome::Kept(None),
            Some(Some(key)) => {
                self.kept_keys.insert(evdev);
                KeyOutcome::Kept(Some(self.run_desktop_key(key)?))
            }
        })
    }
}

/// Agent keystrokes (`key`, `type`) are timed like fast human typing rather than sent all at
/// once: a new key every `KEY_INTERVAL`, each held for `KEY_HOLD`, so neighbouring keys overlap.
/// Clients may handle a key's press and release in one read: imv then starts its key repeat
/// *after* handling the release and cycles images forever. A held key always releases in a
/// later batch than its press.
pub(crate) const KEY_INTERVAL: Duration = Duration::from_millis(5);
pub(crate) const KEY_HOLD: Duration = Duration::from_millis(25);

/// One key event at `at` after the start of a keystroke sequence.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct KeyStep {
    pub(crate) at: Duration,
    pub(crate) code: u32,
    pub(crate) pressed: bool,
}

/// A key and the modifiers that must be down (and no others) when it is pressed.
type Stroke = (u32, Vec<u32>);

/// Lay out a sequence of keystrokes in time. Keys overlap, except that a key still down is
/// released before it is pressed again ("tt" in "kettle"), and each press sees exactly its
/// own modifiers ("Ab" releases Shift before b goes down). Modifiers are released last.
pub(crate) fn plan_strokes(strokes: &[Stroke]) -> Vec<KeyStep> {
    let mut steps = Vec::new();
    let mut held: Vec<(u32, Duration)> = Vec::new();
    let mut mods: Vec<u32> = Vec::new();
    let step = |at, code, pressed| KeyStep { at, code, pressed };
    for (i, (key, want)) in strokes.iter().enumerate() {
        let at = KEY_INTERVAL * i as u32;
        release_held(&mut steps, &mut held, at);
        for &m in mods.iter().rev().filter(|m| !want.contains(m)) {
            steps.push(step(at, m, false));
        }
        mods.retain(|m| want.contains(m));
        for &m in want {
            if !mods.contains(&m) {
                steps.push(step(at, m, true));
                mods.push(m);
            }
        }
        if let Some(pos) = held.iter().position(|&(code, _)| code == *key) {
            held.remove(pos);
            steps.push(step(at, *key, false));
        }
        steps.push(step(at, *key, true));
        held.push((*key, at + KEY_HOLD));
    }
    release_held(&mut steps, &mut held, Duration::MAX);
    let end = steps.last().map_or(Duration::ZERO, |s| s.at);
    for &m in mods.iter().rev() {
        steps.push(step(end, m, false));
    }
    steps
}

fn release_held(steps: &mut Vec<KeyStep>, held: &mut Vec<(u32, Duration)>, until: Duration) {
    held.sort_by_key(|&(_, at)| at);
    while held.first().is_some_and(|&(_, at)| at <= until) {
        let (code, at) = held.remove(0);
        steps.push(KeyStep { at, code, pressed: false });
    }
}

/// The keystrokes for a combo such as "ctrl+s" or "Return".
pub(crate) fn plan_key(combo: &str) -> Result<Vec<KeyStep>, String> {
    let (key, modifiers) = parse_combo(combo)?;
    Ok(plan_strokes(&[(key, modifiers)]))
}

/// The keystrokes that type `text` on a US layout.
pub(crate) fn plan_text(text: &str) -> Result<Vec<KeyStep>, String> {
    let strokes = text
        .chars()
        .map(|c| {
            ascii_key(c)
                .map(|(key, shift)| (key, if shift { vec![SHIFT] } else { vec![] }))
                .ok_or_else(|| format!("unsupported character {c:?} in US keyboard layout"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(plan_strokes(&strokes))
}

fn parse_combo(combo: &str) -> Result<(u32, Vec<u32>), String> {
    let mut rest = combo;
    let mut modifiers = Vec::new();
    // A lone '+' or the second '+' in "ctrl++" is the main key.
    while rest != "+" {
        let Some((prefix, suffix)) = rest.split_once('+') else {
            break;
        };
        let modifier = match prefix.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => CTRL,
            "shift" => SHIFT,
            "alt" => ALT,
            "super" | "meta" => SUPER,
            _ => return Err(format!("unknown modifier {prefix:?}")),
        };
        if !modifiers.contains(&modifier) {
            modifiers.push(modifier);
        }
        rest = suffix;
    }
    // Shortcut notation is case-insensitive for letters: "Ctrl+H" is Ctrl + the H key, not
    // Ctrl+Shift+H (blind trials: "Ctrl+H"/"Ctrl+L" silently missed Chromium's History/address bar).
    // Implicit shift still applies to shifted symbols ("ctrl++"); explicit "shift+" is kept.
    let lowered;
    let rest = if !modifiers.is_empty() && rest.len() == 1 && rest.chars().all(|c| c.is_ascii_alphabetic()) {
        lowered = rest.to_ascii_lowercase();
        lowered.as_str()
    } else {
        rest
    };
    let (key, shift) = named_key(rest).ok_or_else(|| format!("unknown key {rest:?}"))?;
    if shift && !modifiers.contains(&SHIFT) {
        modifiers.push(SHIFT);
    }
    Ok((key, modifiers))
}

fn named_key(name: &str) -> Option<(u32, bool)> {
    if name.len() == 1 {
        return ascii_key(name.chars().next()?);
    }
    // Standard keysym names for symbol keys ("ctrl+plus" to zoom, "ctrl+minus").
    let symbol = match name.to_ascii_lowercase().as_str() {
        "plus" => Some('+'),
        "minus" => Some('-'),
        "equal" | "equals" => Some('='),
        "comma" => Some(','),
        "period" => Some('.'),
        "slash" => Some('/'),
        "backslash" => Some('\\'),
        "semicolon" => Some(';'),
        "apostrophe" => Some('\''),
        "grave" => Some('`'),
        "bracketleft" => Some('['),
        "bracketright" => Some(']'),
        "asterisk" => Some('*'),
        _ => None,
    };
    if let Some(c) = symbol {
        return ascii_key(c);
    }
    let key = match name.to_ascii_lowercase().as_str() {
        "enter" | "return" => 28,
        "tab" => 15,
        "escape" | "esc" => 1,
        "backspace" => 14,
        "delete" | "del" => 111,
        "space" => 57,
        "up" => 103,
        "down" => 108,
        "left" => 105,
        "right" => 106,
        "home" => 102,
        "end" => 107,
        "page_up" | "pageup" => 104,
        "page_down" | "pagedown" => 109,
        "insert" => 110,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        _ => return None,
    };
    Some((key, false))
}

fn ascii_key(c: char) -> Option<(u32, bool)> {
    // Consecutive evdev keycodes across each physical US keyboard row.
    for (start, plain, shifted) in [
        (2, "1234567890-=", "!@#$%^&*()_+"),
        (16, "qwertyuiop[]", "QWERTYUIOP{}"),
        (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
    ] {
        if let Some(index) = plain.find(c) {
            return Some((start + index as u32, false));
        }
        if let Some(index) = shifted.find(c) {
            return Some((start + index as u32, true));
        }
    }
    match c {
        ' ' => Some((57, false)),
        '\t' => Some((15, false)),
        '\n' | '\r' => Some((28, false)),
        '\x08' => Some((14, false)),
        '\x1b' => Some((1, false)),
        '\x7f' => Some((111, false)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_printable_us_ascii_has_a_unique_mapping() {
        let keys: std::collections::HashSet<_> =
            (' '..='~').map(|c| ascii_key(c).unwrap()).collect();
        assert_eq!(keys.len(), 95);
        assert_eq!(ascii_key('A'), Some((30, true)));
        assert_eq!(ascii_key('@'), Some((3, true)));
        assert_eq!(ascii_key('\\'), Some((43, false)));
        assert_eq!(ascii_key('é'), None);
    }

    #[test]
    fn key_combos_include_explicit_and_implicit_shift() {
        assert_eq!(parse_combo("ctrl+shift+t"), Ok((20, vec![CTRL, SHIFT])));
        assert_eq!(parse_combo("alt+Tab"), Ok((15, vec![ALT])));
        assert_eq!(parse_combo("ctrl++"), Ok((13, vec![CTRL, SHIFT])));
        assert_eq!(parse_combo("shift+A"), Ok((30, vec![SHIFT])));
        assert_eq!(parse_combo("Ctrl+H"), Ok((35, vec![CTRL])));
        assert_eq!(parse_combo("Ctrl+Shift+O"), Ok((24, vec![CTRL, SHIFT])));
        assert_eq!(parse_combo("Page_Up"), Ok((104, vec![])));
        assert_eq!(parse_combo("ctrl+plus"), Ok((13, vec![CTRL, SHIFT])));
        assert_eq!(parse_combo("ctrl+equal"), Ok((13, vec![CTRL])));
        assert_eq!(parse_combo("ctrl+minus"), Ok((12, vec![CTRL])));
        assert!(parse_combo("ctrl+").is_err());
    }

    /// Replay steps the way a keyboard would: the character each press produces, given the
    /// modifiers down at that moment. Panics on a press of a key that is already down.
    fn replay(steps: &[KeyStep]) -> String {
        let mut down = std::collections::HashSet::new();
        let mut out = String::new();
        for s in steps {
            if s.pressed {
                assert!(down.insert(s.code), "pressed {} while it was down", s.code);
                if s.code != SHIFT {
                    let shift = down.contains(&SHIFT);
                    let c = (' '..='~')
                        .find(|&c| ascii_key(c) == Some((s.code, shift)))
                        .expect("printable key");
                    out.push(c);
                }
            } else {
                assert!(down.remove(&s.code), "released {} while it was up", s.code);
            }
        }
        assert!(down.is_empty(), "keys left down: {down:?}");
        out
    }

    #[test]
    fn typing_overlaps_keys_without_typos() {
        for text in ["maple-42-kettle", "aAbB", "Hello, World!", "aaa", "AAbb", "~/wifi.txt"] {
            let steps = plan_text(text).unwrap();
            assert!(steps.windows(2).all(|w| w[0].at <= w[1].at), "{text}: out of order");
            assert_eq!(replay(&steps), text);
        }
        // Neighbouring keys really overlap: k2 goes down before k1 comes up.
        let steps = plan_text("ab").unwrap();
        let a_up = steps.iter().find(|s| s.code == 30 && !s.pressed).unwrap().at;
        let b_down = steps.iter().find(|s| s.code == 48 && s.pressed).unwrap().at;
        assert!(b_down < a_up);
    }

    #[test]
    fn a_key_is_never_released_in_the_same_batch_as_its_press() {
        for text in ["kettle", "Right", "x"] {
            let steps = plan_text(text).unwrap();
            let mut pressed_at = std::collections::HashMap::new();
            for s in &steps {
                if s.pressed {
                    pressed_at.insert(s.code, s.at);
                } else if s.code != SHIFT {
                    assert!(s.at > pressed_at[&s.code], "{text}: {s:?}");
                }
            }
        }
        let combo = plan_key("ctrl+s").unwrap();
        assert_eq!(
            combo,
            vec![
                KeyStep { at: Duration::ZERO, code: CTRL, pressed: true },
                KeyStep { at: Duration::ZERO, code: 31, pressed: true },
                KeyStep { at: KEY_HOLD, code: 31, pressed: false },
                KeyStep { at: KEY_HOLD, code: CTRL, pressed: false },
            ]
        );
    }

    #[test]
    fn twenty_characters_take_a_tenth_of_a_second_and_change() {
        let steps = plan_text("/home/agent/wifi.txt").unwrap();
        let end = steps.last().unwrap().at;
        assert_eq!(end, KEY_INTERVAL * 19 + KEY_HOLD);
    }
}
