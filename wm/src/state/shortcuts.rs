//! Which key presses the desktop keeps for itself. Decided in one place, the keyboard's filter,
//! from the keyboard's own modifier state: a named combination from an agent and a raw key
//! from a viewer both arrive there as ordinary key presses.

use smithay::input::keyboard::{Keysym, ModifiersState};

/// Something the desktop does with a key press instead of passing it to the focused window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum DesktopKey {
    /// Alt+Tab: step through the open windows, most recently used first.
    CycleWindows(isize),
    Menu(MenuKey),
    CloseDrawer,
    ToggleMenu,
    Terminal,
    ToggleOverview,
    Overview(bool),
    Timeline,
    Fullscreen,
    CycleWidth,
    NewRow,
    CloseWindow,
    FocusInRow(isize),
    FocusRow(isize),
    SwapInRow(isize),
    MoveRowBy(i32),
    ResizeWidth(isize),
    GoToRow(u32),
    MoveToRow(u32),
}

/// A key pressed while the Menu is open; every key stays in the Menu.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum MenuKey {
    Close,
    Confirm,
    Backspace,
    Up,
    Down,
    SelectAll,
    DeleteWord,
    Text(char),
    /// A key the search box has no use for; it still does not reach the window behind.
    Unused,
}

/// What is on screen that changes which keys the desktop keeps.
#[derive(Clone, Copy, Default)]
pub(crate) struct Showing {
    pub(crate) menu: bool,
    pub(crate) drawer: bool,
    /// Rows of windows with the desktop's bar; without them there are no desktop shortcuts.
    pub(crate) rows: bool,
}

/// What the desktop does with a key press, or `None` when the key belongs to the focused
/// window. `key` is the key itself whatever is held with it (Shift+1 is `1`); `typed` is what
/// it types (`!`).
pub(crate) fn desktop_key(showing: Showing, mods: &ModifiersState, key: Keysym, typed: Keysym) -> Option<DesktopKey> {
    use DesktopKey::*;
    if key.is_modifier_key() {
        return None;
    }
    // Alt belongs to the apps (Alt+F4, Alt+Up, menu letters). Alt+Tab alone is the desktop's.
    if showing.rows && mods.alt && !mods.logo && !mods.ctrl && key == Keysym::Tab {
        return Some(CycleWindows(if mods.shift { -1 } else { 1 }));
    }
    if showing.menu && !mods.logo {
        return Some(Menu(menu_key(mods, key, typed)));
    }
    if showing.drawer && key == Keysym::Escape {
        return Some(CloseDrawer);
    }
    // Desktop shortcuts are on Super (also called Meta).
    let shortcut = if showing.rows && mods.logo && !mods.alt { super_key(mods, key) } else { None };
    // With the Menu open nothing reaches the window behind it.
    shortcut.or(showing.menu.then_some(Menu(MenuKey::Unused)))
}

fn menu_key(mods: &ModifiersState, key: Keysym, typed: Keysym) -> MenuKey {
    if mods.ctrl {
        return match key {
            Keysym::a => MenuKey::SelectAll,
            Keysym::BackSpace => MenuKey::DeleteWord,
            _ => MenuKey::Unused,
        };
    }
    match key {
        Keysym::Escape => MenuKey::Close,
        Keysym::Return | Keysym::KP_Enter => MenuKey::Confirm,
        Keysym::BackSpace => MenuKey::Backspace,
        Keysym::Up => MenuKey::Up,
        Keysym::Down => MenuKey::Down,
        _ => typed
            .key_char()
            .filter(|c| !c.is_control())
            .map_or(MenuKey::Unused, MenuKey::Text),
    }
}

/// The shortcuts worth knowing first, as the default wallpaper lists them: the keys, and what
/// they do. A test below holds each line to what the keys really do.
pub(crate) const GUIDE: [(&str, &str); 10] = [
    ("Super + Space", "Menu"),
    ("Super + Enter", "Terminal"),
    ("Super + Tab", "Overview"),
    ("Super + 1 … 9", "Go to a row"),
    ("Super + Arrows", "Move between windows and rows"),
    ("Super + Shift + Arrows", "Move the window"),
    ("Super + Shift + 1 … 9", "Send the window to a row"),
    ("Super + F", "Fullscreen"),
    ("Super + W", "Close the window"),
    ("Alt + Tab", "Switch window"),
];

fn super_key(mods: &ModifiersState, key: Keysym) -> Option<DesktopKey> {
    use DesktopKey::*;
    let row = digit(key).filter(|n| *n >= 1);
    Some(match (mods.shift, mods.ctrl) {
        (false, false) => match key {
            Keysym::space => ToggleMenu,
            Keysym::Return | Keysym::KP_Enter => Terminal,
            Keysym::Tab => ToggleOverview,
            Keysym::minus => Overview(true),
            Keysym::equal | Keysym::_0 => Overview(false),
            Keysym::p => Timeline,
            Keysym::f => Fullscreen,
            Keysym::r => CycleWidth,
            Keysym::n => NewRow,
            Keysym::w | Keysym::q => CloseWindow,
            Keysym::h | Keysym::Left => FocusInRow(-1),
            Keysym::l | Keysym::Right => FocusInRow(1),
            Keysym::j | Keysym::Down => FocusRow(1),
            Keysym::k | Keysym::Up => FocusRow(-1),
            _ => GoToRow(row?),
        },
        (true, false) => match key {
            // Super+Plus is Shift and the equals key.
            Keysym::equal => Overview(false),
            Keysym::h | Keysym::Left => SwapInRow(-1),
            Keysym::l | Keysym::Right => SwapInRow(1),
            Keysym::j | Keysym::Down => MoveRowBy(1),
            Keysym::k | Keysym::Up => MoveRowBy(-1),
            _ => MoveToRow(row?),
        },
        (false, true) => match key {
            Keysym::h | Keysym::Left => ResizeWidth(-1),
            Keysym::l | Keysym::Right => ResizeWidth(1),
            _ => return None,
        },
        (true, true) => return None,
    })
}

fn digit(key: Keysym) -> Option<u32> {
    key.key_char().and_then(|c| c.to_digit(10))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: Showing = Showing { menu: false, drawer: false, rows: true };
    const MENU: Showing = Showing { menu: true, drawer: false, rows: true };

    fn mods(logo: bool, alt: bool, ctrl: bool, shift: bool) -> ModifiersState {
        ModifiersState { logo, alt, ctrl, shift, ..Default::default() }
    }

    fn key(showing: Showing, m: ModifiersState, k: Keysym) -> Option<DesktopKey> {
        desktop_key(showing, &m, k, k)
    }

    #[test]
    fn alt_goes_to_the_apps_except_alt_tab() {
        assert_eq!(key(ROWS, mods(false, true, false, false), Keysym::Tab), Some(DesktopKey::CycleWindows(1)));
        assert_eq!(key(ROWS, mods(false, true, false, true), Keysym::Tab), Some(DesktopKey::CycleWindows(-1)));
        assert_eq!(key(ROWS, mods(false, true, false, false), Keysym::Up), None);
        assert_eq!(key(ROWS, mods(false, true, false, false), Keysym::F4), None);
    }

    #[test]
    fn plain_and_ctrl_keys_go_to_the_apps() {
        assert_eq!(key(ROWS, mods(false, false, false, false), Keysym::space), None);
        assert_eq!(key(ROWS, mods(false, false, true, false), Keysym::l), None);
        assert_eq!(key(ROWS, mods(false, false, false, false), Keysym::Escape), None);
    }

    #[test]
    fn super_shortcuts_depend_on_what_is_held_with_them() {
        let s = |ctrl, shift, k| key(ROWS, mods(true, false, ctrl, shift), k);
        assert_eq!(s(false, false, Keysym::space), Some(DesktopKey::ToggleMenu));
        assert_eq!(s(false, false, Keysym::Left), Some(DesktopKey::FocusInRow(-1)));
        assert_eq!(s(false, true, Keysym::Left), Some(DesktopKey::SwapInRow(-1)));
        assert_eq!(s(true, false, Keysym::Left), Some(DesktopKey::ResizeWidth(-1)));
        assert_eq!(s(false, false, Keysym::_3), Some(DesktopKey::GoToRow(3)));
        assert_eq!(s(false, true, Keysym::_3), Some(DesktopKey::MoveToRow(3)));
        assert_eq!(s(false, false, Keysym::_0), Some(DesktopKey::Overview(false)));
        assert_eq!(s(false, true, Keysym::equal), Some(DesktopKey::Overview(false)));
        assert_eq!(s(false, false, Keysym::z), None);
    }

    #[test]
    fn the_guide_says_what_the_keys_do() {
        let sup = |shift, k| key(ROWS, mods(true, false, false, shift), k);
        // One line of the guide each, in its order.
        let does = [
            sup(false, Keysym::space) == Some(DesktopKey::ToggleMenu),
            sup(false, Keysym::Return) == Some(DesktopKey::Terminal),
            sup(false, Keysym::Tab) == Some(DesktopKey::ToggleOverview),
            sup(false, Keysym::_1) == Some(DesktopKey::GoToRow(1)) && sup(false, Keysym::_9) == Some(DesktopKey::GoToRow(9)),
            sup(false, Keysym::Right) == Some(DesktopKey::FocusInRow(1)) && sup(false, Keysym::Down) == Some(DesktopKey::FocusRow(1)),
            sup(true, Keysym::Right) == Some(DesktopKey::SwapInRow(1)) && sup(true, Keysym::Down) == Some(DesktopKey::MoveRowBy(1)),
            sup(true, Keysym::_1) == Some(DesktopKey::MoveToRow(1)) && sup(true, Keysym::_9) == Some(DesktopKey::MoveToRow(9)),
            sup(false, Keysym::f) == Some(DesktopKey::Fullscreen),
            sup(false, Keysym::w) == Some(DesktopKey::CloseWindow),
            key(ROWS, mods(false, true, false, false), Keysym::Tab) == Some(DesktopKey::CycleWindows(1)),
        ];
        assert_eq!(does.len(), GUIDE.len());
        for (line, holds) in GUIDE.iter().zip(does) {
            assert!(holds, "the guide's line for {} is wrong", line.0);
        }
    }

    #[test]
    fn a_modifier_alone_is_never_kept() {
        assert_eq!(key(MENU, mods(true, false, false, false), Keysym::Super_L), None);
        assert_eq!(key(ROWS, mods(false, true, false, false), Keysym::Alt_L), None);
    }

    #[test]
    fn without_rows_there_are_no_desktop_shortcuts() {
        let bare = Showing::default();
        assert_eq!(key(bare, mods(true, false, false, false), Keysym::space), None);
        assert_eq!(key(bare, mods(false, true, false, false), Keysym::Tab), None);
    }

    #[test]
    fn every_key_stays_in_the_open_menu() {
        let none = mods(false, false, false, false);
        assert_eq!(key(MENU, none, Keysym::Escape), Some(DesktopKey::Menu(MenuKey::Close)));
        assert_eq!(key(MENU, none, Keysym::F5), Some(DesktopKey::Menu(MenuKey::Unused)));
        assert_eq!(key(MENU, mods(false, false, true, false), Keysym::a), Some(DesktopKey::Menu(MenuKey::SelectAll)));
        assert_eq!(key(MENU, mods(false, false, true, false), Keysym::c), Some(DesktopKey::Menu(MenuKey::Unused)));
        // Shift+1 types what the keyboard says it types.
        assert_eq!(
            desktop_key(MENU, &mods(false, false, false, true), Keysym::_1, Keysym::exclam),
            Some(DesktopKey::Menu(MenuKey::Text('!')))
        );
        // Super shortcuts still work, and an unknown one does not leak to the window behind.
        assert_eq!(key(MENU, mods(true, false, false, false), Keysym::space), Some(DesktopKey::ToggleMenu));
        assert_eq!(key(MENU, mods(true, false, false, false), Keysym::z), Some(DesktopKey::Menu(MenuKey::Unused)));
    }

    #[test]
    fn escape_closes_the_drawer_only_when_it_is_open() {
        let drawer = Showing { drawer: true, ..ROWS };
        assert_eq!(key(drawer, mods(false, false, false, false), Keysym::Escape), Some(DesktopKey::CloseDrawer));
    }
}
