use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState},
    input::{
        keyboard::{FilterResult, Keycode},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    utils::SERIAL_COUNTER,
};

use crate::state::State;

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
            self.key_event(c, if pressed { KeyState::Pressed } else { KeyState::Released });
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

    fn key_event(&mut self, evdev: u32, state: KeyState) {
        self.keyboard.clone().input::<(), _>(
            self,
            Keycode::new(evdev + 8),
            state,
            SERIAL_COUNTER.next_serial(),
            self.time(),
            |_, _, _| FilterResult::Forward,
        );
    }

    fn stroke(&mut self, key: u32, modifiers: &[u32]) {
        for &modifier in modifiers {
            self.key_event(modifier, KeyState::Pressed);
        }
        self.key_event(key, KeyState::Pressed);
        self.key_event(key, KeyState::Released);
        for &modifier in modifiers.iter().rev() {
            self.key_event(modifier, KeyState::Released);
        }
    }

    pub(crate) fn raw_key(&mut self, evdev: u32, pressed: bool) {
        self.key_event(
            evdev,
            if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
        );
        self.flush_input();
    }

    pub(crate) fn key(&mut self, key: &str) -> Result<(), String> {
        let (key, modifiers) = parse_combo(key)?;
        self.stroke(key, &modifiers);
        Ok(())
    }

    pub(crate) fn type_text(&mut self, text: &str) -> Result<usize, String> {
        let keys = text
            .chars()
            .map(|c| {
                ascii_key(c)
                    .ok_or_else(|| format!("unsupported character {c:?} in US keyboard layout"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        for &(key, shift) in &keys {
            self.stroke(key, if shift { &[SHIFT] } else { &[] });
        }
        Ok(keys.len())
    }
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
        assert!(parse_combo("ctrl+").is_err());
    }
}
