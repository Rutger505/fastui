//! Key chords, vim-style key sequences (`gg`, `<C-h>`), actions and the keymap
//! (defaults + `[keys]` from config.toml: action → list of keys, replacing that action's defaults).

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tracing::debug;

/// One key press: code + Ctrl/Alt. Shift is folded into the char (`G`, `?`), except for keys
/// without a char (`<S-Tab>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Chord {
    pub code: Code,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Code {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Tab,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Delete,
    F(u8),
}

impl Chord {
    pub const fn plain(c: char) -> Self {
        Self { code: Code::Char(c), ctrl: false, alt: false, shift: false }
    }

    pub fn from_event(ev: &KeyEvent) -> Option<Self> {
        let m = ev.modifiers;
        let (ctrl, alt) = (m.contains(KeyModifiers::CONTROL), m.contains(KeyModifiers::ALT));
        let mut shift = m.contains(KeyModifiers::SHIFT);
        let code = match ev.code {
            KeyCode::Char(c) => {
                // Shift is in the char itself ('G'); Ctrl+Shift+h arrives as 'H' or 'h'+SHIFT.
                shift = false;
                let c = if ctrl && m.contains(KeyModifiers::SHIFT) { c.to_ascii_uppercase() } else { c };
                Code::Char(c)
            }
            KeyCode::Enter => Code::Enter,
            KeyCode::Esc => Code::Esc,
            KeyCode::Backspace => Code::Backspace,
            KeyCode::Tab => Code::Tab,
            KeyCode::BackTab => {
                shift = true;
                Code::Tab
            }
            KeyCode::Up => Code::Up,
            KeyCode::Down => Code::Down,
            KeyCode::Left => Code::Left,
            KeyCode::Right => Code::Right,
            KeyCode::PageUp => Code::PageUp,
            KeyCode::PageDown => Code::PageDown,
            KeyCode::Home => Code::Home,
            KeyCode::End => Code::End,
            KeyCode::Delete => Code::Delete,
            KeyCode::F(n) => Code::F(n),
            _ => return None,
        };
        Some(Self { code, ctrl, alt, shift })
    }
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.code {
            Code::Char(' ') => "Space".to_string(),
            Code::Char('<') if !self.ctrl && !self.alt => return f.write_str("<lt>"),
            Code::Char(c) if !self.ctrl && !self.alt => return write!(f, "{c}"),
            Code::Char(c) => c.to_string(),
            Code::Enter => "Enter".into(),
            Code::Esc => "Esc".into(),
            Code::Backspace => "BS".into(),
            Code::Tab => "Tab".into(),
            Code::Up => "Up".into(),
            Code::Down => "Down".into(),
            Code::Left => "Left".into(),
            Code::Right => "Right".into(),
            Code::PageUp => "PageUp".into(),
            Code::PageDown => "PageDown".into(),
            Code::Home => "Home".into(),
            Code::End => "End".into(),
            Code::Delete => "Del".into(),
            Code::F(n) => format!("F{n}"),
        };
        let mut pre = String::new();
        if self.ctrl {
            pre.push_str("C-");
        }
        if self.alt {
            pre.push_str("A-");
        }
        if self.shift {
            pre.push_str("S-");
        }
        write!(f, "<{pre}{name}>")
    }
}

/// Parse `"gg"`, `"<C-h>"`, `"<Space>"`, `"G"`, `"<"` into chords. A single char is always
/// literal; `<lt>` is `<` inside sequences.
pub fn parse_keys(s: &str) -> Result<Vec<Chord>> {
    if s.is_empty() {
        bail!("empty key");
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() == 1 {
        return Ok(vec![Chord::plain(chars[0])]);
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<'
            && let Some(end) = chars[i..].iter().position(|&c| c == '>')
            && end > 1
        {
            let inner: String = chars[i + 1..i + end].iter().collect();
            out.push(parse_special(&inner).map_err(|e| anyhow::anyhow!("{s:?}: {e}"))?);
            i += end + 1;
        } else {
            out.push(Chord::plain(chars[i]));
            i += 1;
        }
    }
    Ok(out)
}

fn parse_special(inner: &str) -> Result<Chord> {
    let mut chord = Chord::plain(' ');
    let mut rest = inner;
    loop {
        let lower = rest.to_ascii_lowercase();
        if rest.len() > 2 && (lower.starts_with("c-") || lower.starts_with("a-") || lower.starts_with("m-") || lower.starts_with("s-")) {
            match &lower[..1] {
                "c" => chord.ctrl = true,
                "a" | "m" => chord.alt = true,
                _ => chord.shift = true,
            }
            rest = &rest[2..];
        } else {
            break;
        }
    }
    let lower = rest.to_ascii_lowercase();
    chord.code = match lower.as_str() {
        "space" => Code::Char(' '),
        "lt" => Code::Char('<'),
        "gt" => Code::Char('>'),
        "cr" | "enter" | "return" => Code::Enter,
        "esc" | "escape" => Code::Esc,
        "bs" | "backspace" => Code::Backspace,
        "tab" => Code::Tab,
        "up" => Code::Up,
        "down" => Code::Down,
        "left" => Code::Left,
        "right" => Code::Right,
        "pageup" | "pgup" => Code::PageUp,
        "pagedown" | "pgdn" => Code::PageDown,
        "home" => Code::Home,
        "end" => Code::End,
        "del" | "delete" => Code::Delete,
        f if f.len() >= 2 && f.starts_with('f') && f[1..].parse::<u8>().is_ok() => Code::F(f[1..].parse()?),
        _ => {
            let mut cs = rest.chars();
            match (cs.next(), cs.next()) {
                (Some(c), None) => {
                    // <C-h> means ctrl+h; <S-x> means X.
                    if chord.shift && !chord.ctrl && !chord.alt {
                        chord.shift = false;
                        Code::Char(c.to_ascii_uppercase())
                    } else if chord.ctrl {
                        Code::Char(if chord.shift { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() })
                    } else {
                        Code::Char(c)
                    }
                }
                _ => bail!("unknown key <{inner}>"),
            }
        }
    };
    if let Code::Char(_) = chord.code
        && chord.shift
        && chord.ctrl
    {
        chord.shift = false;
    }
    Ok(chord)
}

pub fn format_keys(keys: &[Chord]) -> String {
    keys.iter().map(|c| c.to_string()).collect()
}

macro_rules! actions {
    ($( $cat:literal { $( $v:ident $name:literal $desc:literal [$($k:literal),*] ;)* } )*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Action { $($($v),*),* }

        impl Action {
            /// In help order: grouped by category.
            pub const ALL: &[Action] = &[$($(Action::$v),*),*];
            pub const CATEGORIES: &[&str] = &[$($cat),*];

            pub fn name(self) -> &'static str {
                match self { $($(Action::$v => $name,)*)* }
            }

            pub fn description(self) -> &'static str {
                match self { $($(Action::$v => $desc,)*)* }
            }

            /// Heading it's listed under in the help overlay.
            pub fn category(self) -> &'static str {
                match self { $($(Action::$v => $cat,)*)* }
            }

            pub fn default_keys(self) -> &'static [&'static str] {
                match self { $($(Action::$v => &[$($k),*],)*)* }
            }

            pub fn from_name(s: &str) -> Option<Action> {
                match s { $($($name => Some(Action::$v),)*)* _ => None }
            }
        }
    };
}

actions! {
    "Panes" {
        FocusLeft "focus_left" "Focus the pane to the left (works in text input too)" ["<C-h>"];
        FocusDown "focus_down" "Focus the pane below" ["<C-j>"];
        FocusUp "focus_up" "Focus the pane above" ["<C-k>"];
        FocusRight "focus_right" "Focus the pane to the right" ["<C-l>"];
    }
    "Move" {
        Down "down" "Move down" ["j", "<Down>"];
        Up "up" "Move up" ["k", "<Up>"];
        Top "top" "Go to the top" ["gg", "<Home>"];
        Bottom "bottom" "Go to the bottom" ["G", "<End>"];
        HalfPageDown "half_page_down" "Half a page down" ["<C-d>"];
        HalfPageUp "half_page_up" "Half a page up" ["<C-u>"];
        PageDown "page_down" "A page down" ["<C-f>", "<PageDown>"];
        PageUp "page_up" "A page up" ["<C-b>", "<PageUp>"];
    }
    "Browse" {
        Activate "activate" "Open (context) / play (track)" ["<Enter>"];
        Open "open" "Open (on a track: its album), focus stays in the pane" ["l", "<Right>"];
        Back "back" "Back (page history); never leaves the pane" ["h", "<BS>", "<Left>"];
        Search "search" "Search the focused list (Search tab: the search box)" ["/", "f"];
        NowPlaying "now_playing" "Toggle the now playing view (cover + lyrics)" ["i"];
        GoAlbum "go_album" "Open the album of the selected (or playing) track" ["ga"];
        GoArtist "go_artist" "Open the artist of the selected (or playing) track" ["gr"];
        GoContext "go_context" "Open what's playing (its playlist/album)" ["gp"];
        Refresh "refresh" "Reload the current page from Spotify" ["R"];
    }
    "Tabs" {
        TabHome "tab_home" "Home (recently played)" ["1"];
        TabSearch "tab_search" "Search Spotify (Search tab, typing in the box)" ["2"];
        TabLiked "tab_liked" "Liked Songs" ["3"];
        TabPlaylists "tab_playlists" "Playlists" ["4"];
        TabAlbums "tab_albums" "Albums" ["5"];
        TabArtists "tab_artists" "Artists" ["6"];
        TabMadeForYou "tab_made_for_you" "Made For You" ["7"];
        TabQueue "tab_queue" "Queue" ["8"];
    }
    "Playback" {
        PlaySelected "play_selected" "Play the selected item directly (also playlists/albums)" ["P"];
        PlayPause "play_pause" "Play/pause" ["<Space>"];
        Next "next" "Next track" ["n"];
        Previous "previous" "Previous track" ["p"];
        SeekBack "seek_back" "Seek back 5 s" ["<lt>", ","];
        SeekForward "seek_forward" "Seek forward 5 s" [">", "."];
        VolumeUp "volume_up" "Volume up" ["+", "="];
        VolumeDown "volume_down" "Volume down" ["-", "_"];
        Shuffle "shuffle" "Toggle shuffle" ["s"];
        Repeat "repeat" "Cycle repeat off/context/track" ["r"];
        AddToQueue "add_to_queue" "Add the selected track to the queue" ["a"];
        Devices "devices" "Devices: move playback to another device or here, control a Jam" ["c"];
    }
    "Library" {
        Like "like" "Like/unlike the playing track" ["x"];
        LikeSelected "like_selected" "Like/unlike the selected track, save/unsave an album, follow/unfollow an artist" ["X"];
        SavePage "save_page" "Save/unsave the open album, follow/unfollow the open artist (else the selected album/artist)" ["S"];
        AddToPlaylist "add_to_playlist" "Add the selected (or playing) track to one of your playlists" ["A"];
        Remove "remove" "Remove: a queued track (Queue), a track from an own playlist, a playlist from the library (Playlists, asks first)" ["d"];
        NewPlaylist "new_playlist" "Create a playlist (asks for its name)" ["N"];
        RenamePlaylist "rename_playlist" "Rename the selected or open own playlist" ["e"];
    }
    "General" {
        Help "help" "Help (this list)" ["?"];
        UploadLogs "upload_logs" "Upload the log since the last upload (bug report; status line shows the object key)" ["gl"];
        Cancel "cancel" "Close view/overlay, leave input, clear filter" ["<Esc>", "q"];
        Quit "quit" "Quit" ["<C-c>"];
    }
}

/// Old `[keys]` names, still accepted: their keys are added to the action's (default or
/// configured) keys instead of replacing them, so an old config keeps the new default too.
const ALIASES: &[(&str, Action)] = &[("filter", Action::Search), ("remove_from_queue", Action::Remove)];

/// Result of feeding one chord to the keymap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    Action(Action),
    /// Prefix of a longer binding (`g` of `gg`): wait for the next key.
    Pending,
    Unbound,
}

#[derive(Debug, Clone)]
pub struct Keymap {
    bindings: BTreeMap<Vec<Chord>, Action>,
    pending: Vec<Chord>,
}

impl Keymap {
    pub fn defaults() -> Self {
        Self::with_overrides(&BTreeMap::new()).expect("default keys parse")
    }

    /// Defaults, with each action in `overrides` rebound to exactly its listed keys. A key
    /// taken by an override is removed from the action that had it by default.
    pub fn with_overrides(overrides: &BTreeMap<String, Vec<String>>) -> Result<Self> {
        let mut user: BTreeMap<Action, Vec<Vec<Chord>>> = BTreeMap::new();
        let mut aliased: Vec<(Action, Vec<Vec<Chord>>)> = Vec::new();
        for (name, keys) in overrides {
            let parsed = || keys.iter().map(|k| parse_keys(k)).collect::<Result<Vec<_>>>();
            if let Some(action) = Action::from_name(name) {
                user.insert(action, parsed()?);
            } else if let Some(&(_, action)) = ALIASES.iter().find(|(old, _)| old == name) {
                debug!("[keys]: {name} is an old name of {}, its keys are added", action.name());
                aliased.push((action, parsed()?));
            } else {
                let known: Vec<&str> = Action::ALL.iter().map(|a| a.name()).collect();
                bail!("[keys]: unknown action {name:?}; known: {}", known.join(", "));
            }
        }
        let mut bindings = BTreeMap::new();
        for &a in Action::ALL {
            if user.contains_key(&a) {
                continue;
            }
            for k in a.default_keys() {
                bindings.insert(parse_keys(k)?, a);
            }
        }
        for (a, seqs) in user.into_iter().chain(aliased) {
            for seq in seqs {
                if let Some(old) = bindings.insert(seq.clone(), a)
                    && old != a
                {
                    debug!("key {} moved from {} to {} by config", format_keys(&seq), old.name(), a.name());
                }
            }
        }
        // A sequence that's a prefix of another would never fire: drop the longer one.
        let keys: Vec<Vec<Chord>> = bindings.keys().cloned().collect();
        for k in &keys {
            for other in &keys {
                if other.len() > k.len() && other.starts_with(k) && bindings.remove(other).is_some() {
                    debug!("key {} shadowed by {}, dropped", format_keys(other), format_keys(k));
                }
            }
        }
        Ok(Self { bindings, pending: Vec::new() })
    }

    pub fn feed(&mut self, chord: Chord) -> Feed {
        self.pending.push(chord);
        if let Some(&a) = self.bindings.get(&self.pending) {
            self.pending.clear();
            return Feed::Action(a);
        }
        if self.bindings.keys().any(|k| k.starts_with(&self.pending)) {
            return Feed::Pending;
        }
        // Not a continuation: start over with just this key.
        let was_pending = self.pending.len() > 1;
        self.pending.clear();
        if was_pending {
            return self.feed(chord);
        }
        Feed::Unbound
    }

    /// The single-chord action, without touching the pending sequence (text input mode).
    pub fn lookup(&self, chord: Chord) -> Option<Action> {
        self.bindings.get(&vec![chord]).copied()
    }

    pub fn clear_pending(&mut self) {
        self.pending.clear();
    }

    pub fn pending(&self) -> &[Chord] {
        &self.pending
    }

    pub fn keys_for(&self, action: Action) -> Vec<String> {
        self.bindings.iter().filter(|(_, a)| **a == action).map(|(k, _)| format_keys(k)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl(c: char) -> Chord {
        Chord { ctrl: true, ..Chord::plain(c) }
    }

    #[test]
    fn parses_vim_notation() {
        assert_eq!(parse_keys("gg").unwrap(), vec![Chord::plain('g'), Chord::plain('g')]);
        assert_eq!(parse_keys("<C-h>").unwrap(), vec![ctrl('h')]);
        assert_eq!(parse_keys("<c-H>").unwrap(), vec![ctrl('h')]);
        assert_eq!(parse_keys("<Space>").unwrap(), vec![Chord::plain(' ')]);
        assert_eq!(parse_keys("<").unwrap(), vec![Chord::plain('<')]);
        assert_eq!(parse_keys("<lt>").unwrap(), vec![Chord::plain('<')]);
        assert_eq!(parse_keys("<S-x>").unwrap(), vec![Chord::plain('X')]);
        assert_eq!(parse_keys("<CR>").unwrap()[0].code, Code::Enter);
        assert_eq!(parse_keys("<S-Tab>").unwrap()[0], Chord { code: Code::Tab, ctrl: false, alt: false, shift: true });
        assert_eq!(parse_keys("<F5>").unwrap()[0].code, Code::F(5));
        assert!(parse_keys("<nope>").is_err());
        assert!(parse_keys("").is_err());
    }

    #[test]
    fn display_round_trips() {
        for s in ["gg", "<C-h>", "<Space>", "<lt>", "G", "<Enter>", "<S-Tab>", ">"] {
            let k = parse_keys(s).unwrap();
            assert_eq!(parse_keys(&format_keys(&k)).unwrap(), k, "{s}");
        }
    }

    #[test]
    fn defaults_have_no_conflicts_or_shadowing() {
        let mut seen: BTreeMap<Vec<Chord>, Action> = BTreeMap::new();
        for &a in Action::ALL {
            for k in a.default_keys() {
                let seq = parse_keys(k).unwrap();
                if let Some(other) = seen.insert(seq.clone(), a) {
                    panic!("{k} bound to {} and {}", other.name(), a.name());
                }
            }
        }
        for k in seen.keys() {
            for o in seen.keys() {
                assert!(!(o.len() > k.len() && o.starts_with(k)), "{} shadows {}", format_keys(k), format_keys(o));
            }
        }
        let km = Keymap::defaults();
        for &a in Action::ALL {
            assert_eq!(km.keys_for(a).len(), a.default_keys().len(), "{}", a.name());
        }
    }

    #[test]
    fn sequences_and_restart() {
        let mut km = Keymap::defaults();
        assert_eq!(km.feed(Chord::plain('g')), Feed::Pending);
        assert_eq!(km.feed(Chord::plain('g')), Feed::Action(Action::Top));
        assert_eq!(km.feed(Chord::plain('g')), Feed::Pending);
        // g then j: not a sequence, j alone still works.
        assert_eq!(km.feed(Chord::plain('j')), Feed::Action(Action::Down));
        assert_eq!(km.feed(Chord::plain('G')), Feed::Action(Action::Bottom));
        assert_eq!(km.feed(ctrl('l')), Feed::Action(Action::FocusRight));
        assert_eq!(km.feed(Chord::plain('Z')), Feed::Unbound);
    }

    #[test]
    fn overrides_replace_and_steal() {
        let mut o = BTreeMap::new();
        o.insert("next".to_string(), vec!["<C-n>".to_string(), "j".to_string()]);
        let mut km = Keymap::with_overrides(&o).unwrap();
        assert_eq!(km.feed(ctrl('n')), Feed::Action(Action::Next));
        assert_eq!(km.feed(Chord::plain('j')), Feed::Action(Action::Next));
        assert_eq!(km.feed(Chord::plain('n')), Feed::Unbound);
        assert_eq!(km.keys_for(Action::Down), vec!["<Down>"]);
        o.insert("nope".into(), vec!["z".into()]);
        assert!(Keymap::with_overrides(&o).unwrap_err().to_string().contains("unknown action"));
    }

    #[test]
    fn q_cancels_and_only_ctrl_c_quits() {
        let mut km = Keymap::defaults();
        assert_eq!(km.feed(Chord::plain('q')), Feed::Action(Action::Cancel));
        assert_eq!(km.feed(ctrl('c')), Feed::Action(Action::Quit));
    }

    #[test]
    fn old_filter_name_adds_keys_to_search() {
        let mut o = BTreeMap::new();
        o.insert("filter".to_string(), vec!["F".to_string()]);
        let mut km = Keymap::with_overrides(&o).unwrap();
        assert_eq!(km.feed(Chord::plain('F')), Feed::Action(Action::Search));
        assert_eq!(km.feed(Chord::plain('/')), Feed::Action(Action::Search));
        o.insert("search".to_string(), vec!["S".to_string()]);
        let mut km = Keymap::with_overrides(&o).unwrap();
        assert_eq!(km.feed(Chord::plain('/')), Feed::Unbound);
        assert_eq!(km.feed(Chord::plain('S')), Feed::Action(Action::Search));
        assert_eq!(km.feed(Chord::plain('F')), Feed::Action(Action::Search));
    }

    #[test]
    fn old_remove_from_queue_name_adds_keys_to_remove() {
        let mut o = BTreeMap::new();
        o.insert("remove_from_queue".to_string(), vec!["D".to_string()]);
        let mut km = Keymap::with_overrides(&o).unwrap();
        assert_eq!(km.feed(Chord::plain('D')), Feed::Action(Action::Remove));
        assert_eq!(km.feed(Chord::plain('d')), Feed::Action(Action::Remove));
    }

    #[test]
    fn config_toml_keys_table() {
        let c: crate::config::Config = toml::from_str("[keys]\nquit = [\"Q\"]\nfocus_left = [\"<C-h>\", \"H\"]\n").unwrap();
        let mut km = Keymap::with_overrides(&c.keys).unwrap();
        assert_eq!(km.feed(Chord::plain('Q')), Feed::Action(Action::Quit));
        assert_eq!(km.feed(ctrl('c')), Feed::Unbound);
        assert_eq!(km.feed(Chord::plain('H')), Feed::Action(Action::FocusLeft));
    }

    #[test]
    fn event_to_chord() {
        use crossterm::event::{KeyEvent, KeyModifiers};
        let ev = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL);
        assert_eq!(Chord::from_event(&ev), Some(ctrl('h')));
        let ev = KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT);
        assert_eq!(Chord::from_event(&ev), Some(Chord::plain('G')));
        let ev = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(Chord::from_event(&ev).unwrap().code, Code::Tab);
    }
}
