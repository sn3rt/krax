//! The key menu (alt+?): every binding in effect, meaning the defaults with
//! the config's changes applied, grouped and described so it reads as a
//! cheat sheet. Enter runs the highlighted row.

use std::collections::{BTreeMap, HashMap};

use super::layout::Dir;
use crate::config::{Action, Binding, SplitKind, TabTarget};
use crate::keys::{Chord, KeyCode};

/// The menu's sections, in the order they are shown.
const SECTIONS: [&str; 5] = ["panes", "tabs", "floats", "sessions", "other"];

#[derive(Clone, Debug, PartialEq)]
pub enum HelpEntry {
    Heading(&'static str),
    Key {
        keys: String,
        desc: String,
        /// What enter runs; `None` for a family row (`alt+1..9`), which
        /// stands for several bindings at once.
        run: Option<Binding>,
    },
}

#[derive(Clone, Debug)]
pub struct HelpState {
    pub entries: Vec<HelpEntry>,
    /// Always a `Key` row (there is one: alt+? itself, or whatever the
    /// config left).
    pub selected: usize,
}

impl HelpState {
    pub fn new(keys: &HashMap<Chord, Binding>, desc: &HashMap<Chord, String>) -> HelpState {
        let entries = entries(keys, desc);
        let selected = entries
            .iter()
            .position(|e| matches!(e, HelpEntry::Key { .. }))
            .unwrap_or(0);
        HelpState { entries, selected }
    }

    fn keys(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e, HelpEntry::Key { .. }))
            .map(|(i, _)| i)
    }

    /// Move the highlight `n` rows down (or up), over headings, stopping at
    /// the ends.
    pub fn step(&mut self, n: isize) {
        let rows: Vec<usize> = self.keys().collect();
        let Some(at) = rows.iter().position(|&i| i == self.selected) else {
            return;
        };
        let to = (at as isize + n).clamp(0, rows.len().saturating_sub(1) as isize);
        self.selected = rows[to as usize];
    }

    pub fn first(&mut self) {
        let to = self.keys().next();
        if let Some(i) = to {
            self.selected = i;
        }
    }

    pub fn last(&mut self) {
        let to = self.keys().next_back();
        if let Some(i) = to {
            self.selected = i;
        }
    }

    /// The highlighted row's binding, if it is a single one.
    pub fn selected_run(&self) -> Option<&Binding> {
        match self.entries.get(self.selected) {
            Some(HelpEntry::Key { run, .. }) => run.as_ref(),
            _ => None,
        }
    }
}

/// Section and position within it, so related keys sit together in a
/// sensible order whatever chords the config chose.
fn place(b: &Binding) -> (usize, u8) {
    use Action::*;
    let Binding::Action(a) = b else {
        return (4, 9);
    };
    match a {
        Focus(_) => (0, 0),
        Resize(..) => (0, 1),
        Split(SplitKind::Auto) => (0, 2),
        Split(SplitKind::Right) => (0, 3),
        Split(SplitKind::Down) => (0, 4),
        ClosePane => (0, 5),
        Zoom => (0, 6),
        Equalize => (0, 7),
        Swap(_) => (0, 8),
        Rotate => (0, 9),
        PaneToTab(_) => (0, 10),
        TabNew => (1, 0),
        TabSelect(_) => (1, 1),
        TabPrev => (1, 2),
        TabNext => (1, 3),
        TabLast => (1, 4),
        TabRename => (1, 5),
        TabClose => (1, 6),
        FloatToggle(_) => (2, 0),
        FloatShow(_) => (2, 1),
        FloatHide(_) => (2, 2),
        FloatHideAll => (2, 3),
        SessionPicker => (3, 0),
        SessionPrev => (3, 1),
        SessionNext => (3, 2),
        SessionNew => (3, 3),
        SessionRename => (3, 4),
        SessionCd => (3, 5),
        Detach => (3, 6),
        Scroll => (4, 0),
        Copy => (4, 1),
        Lock => (4, 2),
        Reload => (4, 3),
        Send(_) => (4, 4),
        Help => (4, 5),
    }
}

/// Actions that come as a family over a direction or an index, so their
/// keys share one row: `alt+h/j/k/l  focus pane`. Returns the member's place
/// in the family and the family's description.
fn family(a: &Action) -> Option<(u16, &'static str)> {
    let dir = |d: &Dir| match d {
        Dir::Left => 0,
        Dir::Down => 1,
        Dir::Up => 2,
        Dir::Right => 3,
    };
    match a {
        Action::Focus(d) => Some((dir(d), "focus pane")),
        Action::Resize(d, _) => Some((dir(d), "resize pane")),
        Action::Swap(d) => Some((dir(d), "swap pane")),
        Action::TabSelect(n) => Some((*n as u16, "go to tab")),
        _ => None,
    }
}

fn dir_name(d: &Dir) -> &'static str {
    match d {
        Dir::Left => "left",
        Dir::Down => "down",
        Dir::Up => "up",
        Dir::Right => "right",
    }
}

/// A built-in action in words.
pub fn describe(a: &Action) -> String {
    use Action::*;
    match a {
        Focus(d) => format!("focus {}", dir_name(d)),
        Resize(d, _) => format!("resize {}", dir_name(d)),
        Split(SplitKind::Auto) => "new pane".into(),
        Split(SplitKind::Right) => "split right".into(),
        Split(SplitKind::Down) => "split down".into(),
        ClosePane => "close pane".into(),
        Zoom => "zoom pane".into(),
        Equalize => "equalize panes".into(),
        Swap(d) => format!("swap pane {}", dir_name(d)),
        Rotate => "turn splits".into(),
        PaneToTab(TabTarget::Prev) => "pane to previous tab".into(),
        PaneToTab(TabTarget::Next) => "pane to next tab".into(),
        PaneToTab(TabTarget::New) => "pane to new tab".into(),
        PaneToTab(TabTarget::Index(n)) => format!("pane to tab {n}"),
        TabNew => "new tab".into(),
        TabSelect(n) => format!("go to tab {n}"),
        TabPrev => "previous tab".into(),
        TabNext => "next tab".into(),
        TabLast => "last tab".into(),
        TabRename => "rename tab".into(),
        TabClose => "close tab".into(),
        FloatToggle(n) => format!("toggle {n}"),
        FloatShow(n) => format!("show {n}"),
        FloatHide(n) => format!("hide {n}"),
        FloatHideAll => "hide all floats".into(),
        SessionPicker => "sessions & tabs".into(),
        SessionPrev => "previous session".into(),
        SessionNext => "next session".into(),
        SessionNew => "new session".into(),
        SessionRename => "rename session".into(),
        SessionCd => "change session folder".into(),
        Detach => "detach".into(),
        Scroll => "scroll / copy mode".into(),
        Copy => "copy selection".into(),
        Lock => "lock keys".into(),
        Reload => "reload config".into(),
        Send(t) => {
            let t: String = t.escape_debug().collect();
            let t = if t.chars().count() > 24 {
                format!("{}…", t.chars().take(23).collect::<String>())
            } else {
                t
            };
            format!("send \"{t}\"")
        }
        Help => "this menu".into(),
    }
}

/// Several keys sharing their modifiers, written once: `alt+h/j/k/l`,
/// `alt+arrows`, `alt+1..9`.
fn family_label(chords: &[Chord]) -> String {
    let mods = chords[0].mods_label();
    let keys: Vec<String> = chords.iter().map(Chord::key_label).collect();
    let arrows = [KeyCode::Left, KeyCode::Down, KeyCode::Up, KeyCode::Right];
    if chords.len() == 4 && arrows.iter().all(|a| chords.iter().any(|c| c.code == *a)) {
        return format!("{mods}arrows");
    }
    let digits: Option<Vec<u32>> = chords
        .iter()
        .map(|c| match c.code {
            KeyCode::Char(ch) => ch.to_digit(10),
            _ => None,
        })
        .collect();
    if let Some(d) = digits
        && d.len() >= 3
        && d.windows(2).all(|w| w[1] == w[0] + 1)
    {
        return format!("{mods}{}..{}", d[0], d[d.len() - 1]);
    }
    format!("{mods}{}", keys.join("/"))
}

/// The menu's rows: one heading per section that has keys, then its keys in
/// order. Families share a row unless the config described a member itself.
pub fn entries(keys: &HashMap<Chord, Binding>, desc: &HashMap<Chord, String>) -> Vec<HelpEntry> {
    // (section, order, named key, keys label) -> row: letters before named
    // keys (`alt+h/j/k/l`, then `alt+arrows`), the label breaking ties.
    let mut rows: BTreeMap<(usize, u8, bool, String), HelpEntry> = BTreeMap::new();
    // Family members by (place, family, modifiers, letter or named key).
    type FamilyKey = ((usize, u8), &'static str, String, bool);
    let mut families: BTreeMap<FamilyKey, Vec<(u16, Chord, Binding)>> = BTreeMap::new();

    for (chord, b) in keys {
        let (section, order) = place(b);
        let own = desc.get(chord);
        if own.is_none()
            && let Binding::Action(a) = b
            && let Some((member, name)) = family(a)
        {
            let char_key = matches!(chord.code, KeyCode::Char(_));
            families
                .entry(((section, order), name, chord.mods_label(), char_key))
                .or_default()
                .push((member, *chord, b.clone()));
            continue;
        }
        let text = match (own, b) {
            (Some(d), _) => d.clone(),
            (None, Binding::Action(a)) => describe(a),
            (None, Binding::Lua(_)) => "function".into(),
        };
        let label = chord.to_string();
        let named = !matches!(chord.code, KeyCode::Char(_));
        rows.insert(
            (section, order, named, label.clone()),
            HelpEntry::Key {
                keys: label,
                desc: text,
                run: Some(b.clone()),
            },
        );
    }
    for (((section, order), name, _, char_key), mut members) in families {
        members.sort_by_key(|(m, c, _)| (*m, c.to_string()));
        let (keys, desc, run) = if let [(_, c, b)] = members.as_slice() {
            let Binding::Action(a) = b else { continue };
            (c.to_string(), describe(a), Some(b.clone()))
        } else {
            let chords: Vec<Chord> = members.iter().map(|(_, c, _)| *c).collect();
            (family_label(&chords), name.to_string(), None)
        };
        rows.insert(
            (section, order, !char_key, keys.clone()),
            HelpEntry::Key { keys, desc, run },
        );
    }

    let mut out = Vec::new();
    let mut last = None;
    for ((section, ..), row) in rows {
        if last != Some(section) {
            out.push(HelpEntry::Heading(SECTIONS[section]));
            last = Some(section);
        }
        out.push(row);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::default_keys;

    fn row<'a>(e: &'a [HelpEntry], desc: &str) -> Option<&'a str> {
        e.iter().find_map(|x| match x {
            HelpEntry::Key { keys, desc: d, .. } if d == desc => Some(keys.as_str()),
            _ => None,
        })
    }

    fn headings(e: &[HelpEntry]) -> Vec<&'static str> {
        e.iter()
            .filter_map(|x| match x {
                HelpEntry::Heading(h) => Some(*h),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_defaults_read_as_a_short_grouped_sheet() {
        let e = entries(&default_keys(), &HashMap::new());
        assert_eq!(
            headings(&e),
            ["panes", "tabs", "floats", "sessions", "other"]
        );
        // Families share a row: letters and arrows each get one.
        let focus: Vec<&str> = e
            .iter()
            .filter_map(|x| match x {
                HelpEntry::Key { keys, desc, .. } if desc == "focus pane" => Some(keys.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(focus, ["alt+h/j/k/l", "alt+arrows"]);
        assert_eq!(row(&e, "go to tab"), Some("alt+1..9"));
        assert_eq!(row(&e, "detach"), Some("alt+d"));
        assert_eq!(row(&e, "this menu"), Some("alt+?"));
        assert_eq!(row(&e, "toggle scratch"), Some("alt+f"));
        // Short enough to be a little menu, not a wall.
        assert!(e.len() <= 40, "{} rows", e.len());
    }

    #[test]
    fn the_config_wins_over_the_defaults() {
        let mut keys = default_keys();
        let mut desc = HashMap::new();
        let c = |s: &str| Chord::parse(s).unwrap();
        keys.remove(&c("alt+d"));
        keys.insert(
            c("alt+y"),
            Binding::Action(Action::FloatToggle("fex".into())),
        );
        keys.insert(c("alt+p"), Binding::Lua(1));
        desc.insert(c("alt+p"), "show pane info".to_string());
        keys.insert(c("alt+h"), Binding::Action(Action::Zoom));
        let e = entries(&keys, &desc);
        assert_eq!(row(&e, "detach"), None, "an unbound default is gone");
        assert_eq!(row(&e, "toggle fex"), Some("alt+y"));
        assert_eq!(row(&e, "show pane info"), Some("alt+p"));
        assert_eq!(row(&e, "zoom pane"), Some("alt+h"));
        assert!(
            e.iter()
                .any(|x| matches!(x, HelpEntry::Key { keys, .. } if keys == "alt+j/k/l")),
            "the family shrinks to what is left of it"
        );
    }

    #[test]
    fn the_highlight_skips_headings_and_runs_single_bindings() {
        let mut h = HelpState::new(&default_keys(), &HashMap::new());
        assert!(matches!(h.entries[0], HelpEntry::Heading("panes")));
        assert_eq!(h.selected, 1);
        assert_eq!(h.selected_run(), None, "a family row stands for several");
        h.last();
        assert_eq!(h.selected_run(), Some(&Binding::Action(Action::Help)));
        h.step(1);
        assert_eq!(h.selected_run(), Some(&Binding::Action(Action::Help)));
        h.first();
        h.step(-1);
        assert_eq!(h.selected, 1);
        // Down through a section's end lands on the next section's first key.
        let tabs = h
            .entries
            .iter()
            .position(|x| *x == HelpEntry::Heading("tabs"))
            .unwrap();
        h.selected = tabs - 1;
        h.step(1);
        assert_eq!(h.selected, tabs + 1);
    }
}
