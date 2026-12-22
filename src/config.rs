//! Configuration file and key bindings.

use crate::keys::{ALT, CTRL, SHIFT, SUPER};
use crate::layout::Dir;
use crate::term::{Palette, parse_color};
use std::path::PathBuf;
use std::rc::Rc;
use xkbcommon::xkb;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    None,
    SplitRight,
    SplitDown,
    Focus(Dir),
    /// Direction and number of cells.
    Resize(Dir, i32),
    NextPane,
    LastPane,
    SwapNext,
    SwapPrev,
    BreakPane,
    ClosePane,
    Zoom,
    NextLayout,
    NewTab,
    CloseTab,
    RenameTab,
    NextTab,
    PrevTab,
    LastTab,
    Tab(usize),
    CopyMode,
    Search,
    Copy,
    Paste,
    PastePrimary,
    PageUp,
    PageDown,
    FontBigger,
    FontSmaller,
    FontReset,
    ShowUrls,
    PromptPrev,
    PromptNext,
    Fullscreen,
    NewWindow,
    Reload,
    SendPrefix,
}

impl Action {
    /// Actions that may repeat while the key is held or, after the prefix, be pressed again.
    pub fn repeats(self) -> bool {
        use Action::*;
        matches!(self, Resize(..) | PromptPrev | PromptNext | PageUp | PageDown | FontBigger | FontSmaller)
    }

    fn parse(s: &str) -> Option<Action> {
        use Action::*;
        let (name, arg) = s.split_once(' ').unwrap_or((s, ""));
        let dir = |s: &str| match s {
            "left" => Some(Dir::Left),
            "down" => Some(Dir::Down),
            "up" => Some(Dir::Up),
            "right" => Some(Dir::Right),
            _ => Option::None,
        };
        Some(match name {
            "none" => None,
            "split-right" => SplitRight,
            "split-down" => SplitDown,
            "focus" => Focus(dir(arg)?),
            "resize" => {
                let (d, n) = arg.split_once(' ').unwrap_or((arg, "5"));
                Resize(dir(d)?, n.trim().parse().ok()?)
            }
            "next-pane" => NextPane,
            "last-pane" => LastPane,
            "swap-next" => SwapNext,
            "swap-prev" => SwapPrev,
            "break-pane" => BreakPane,
            "close-pane" => ClosePane,
            "zoom" => Zoom,
            "next-layout" => NextLayout,
            "new-tab" => NewTab,
            "close-tab" => CloseTab,
            "rename-tab" => RenameTab,
            "next-tab" => NextTab,
            "prev-tab" => PrevTab,
            "last-tab" => LastTab,
            "tab" => Tab(arg.trim().parse().ok()?),
            "copy-mode" => CopyMode,
            "search" => Search,
            "copy" => Copy,
            "paste" => Paste,
            "paste-primary" => PastePrimary,
            "page-up" => PageUp,
            "page-down" => PageDown,
            "font-bigger" => FontBigger,
            "font-smaller" => FontSmaller,
            "font-reset" => FontReset,
            "show-urls" => ShowUrls,
            "prompt-prev" => PromptPrev,
            "prompt-next" => PromptNext,
            "fullscreen" => Fullscreen,
            "new-window" => NewWindow,
            "reload" => Reload,
            "send-prefix" => SendPrefix,
            _ => return Option::None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Key {
    pub mods: u8,
    pub sym: u32,
}

impl Key {
    /// Canonical form: letters are lower case, Shift is dropped for other printable
    /// characters because the symbol already reflects it.
    pub fn new(mut mods: u8, sym: u32) -> Key {
        let mut sym = crate::keys::normalize(sym);
        if (0x41..=0x5a).contains(&sym) {
            sym += 0x20;
        } else if (0x21..0x7f).contains(&sym) && !(0x61..=0x7a).contains(&sym) {
            mods &= !SHIFT;
        }
        Key { mods, sym }
    }

    pub fn parse(s: &str) -> Option<Key> {
        let (mut mods, mut rest) = (0, s.trim());
        while let Some((m, r)) = rest.split_once('+') {
            if r.is_empty() {
                break;
            }
            mods |= match m.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => CTRL,
                "alt" | "mod1" => ALT,
                "shift" => SHIFT,
                "super" | "mod4" => SUPER,
                _ => return None,
            };
            rest = r;
        }
        let mut chars = rest.chars();
        let sym = match (chars.next()?, chars.next()) {
            (c, None) => {
                if c.is_ascii_uppercase() {
                    mods |= SHIFT;
                }
                xkb::utf32_to_keysym(c as u32).raw()
            }
            _ => xkb::keysym_from_name(rest, xkb::KEYSYM_CASE_INSENSITIVE).raw(),
        };
        (sym != 0).then(|| Key::new(mods, sym))
    }
}

const PREFIX_KEYS: &str = "
Ctrl+a=send-prefix
Return=split-right
|=split-right
\\=split-right
%=split-right
-=split-down
\"=split-down
h=focus left
j=focus down
k=focus up
l=focus right
Left=focus left
Down=focus down
Up=focus up
Right=focus right
H=resize left
J=resize down
K=resize up
L=resize right
Ctrl+Left=resize left 1
Ctrl+Down=resize down 1
Ctrl+Up=resize up 1
Ctrl+Right=resize right 1
o=next-pane
;=last-pane
}=swap-next
{=swap-prev
!=break-pane
x=close-pane
z=zoom
space=next-layout
c=new-tab
t=new-tab
&=close-tab
,=rename-tab
n=next-tab
p=prev-tab
Tab=last-tab
1=tab 1
2=tab 2
3=tab 3
4=tab 4
5=tab 5
6=tab 6
7=tab 7
8=tab 8
9=tab 9
[=copy-mode
/=search
]=paste
u=show-urls
r=reload
";

const KEYS: &str = "
Alt+Return=split-right
Alt+\\=split-right
Alt+-=split-down
Alt+h=focus left
Alt+j=focus down
Alt+k=focus up
Alt+l=focus right
Alt+x=close-pane
Alt+z=zoom
Alt+t=new-tab
Alt+1=tab 1
Alt+2=tab 2
Alt+3=tab 3
Alt+4=tab 4
Alt+5=tab 5
Ctrl+Shift+c=copy
Ctrl+Shift+v=paste
Shift+Insert=paste-primary
Ctrl+Shift+r=search
Ctrl+Shift+o=show-urls
Ctrl+Shift+z=prompt-prev
Ctrl+Shift+x=prompt-next
Ctrl+Shift+n=new-window
Shift+Page_Up=page-up
Shift+Page_Down=page-down
Ctrl+plus=font-bigger
Ctrl+equal=font-bigger
Ctrl+minus=font-smaller
Ctrl+0=font-reset
";

#[derive(Clone, Copy, PartialEq)]
pub enum BarPos {
    Top,
    Bottom,
    None,
}

pub struct Config {
    pub shell: Vec<String>,
    pub login: bool,
    pub term: String,
    pub font: String,
    pub fallback_font: String,
    pub maximized: bool,
    pub size: (i32, i32),
    pub scrollback: usize,
    pub wheel_lines: usize,
    pub copy_on_select: bool,
    pub alpha: u8,
    pub pal: Rc<Palette>,
    pub bar: BarPos,
    pub bar_fg: u32,
    pub bar_bg: u32,
    pub accent: u32,
    pub border: u32,
    pub border_active: u32,
    pub prefix: Option<Key>,
    pub keys: Vec<(Key, Action)>,
    pub prefix_keys: Vec<(Key, Action)>,
}

fn bind(list: &mut Vec<(Key, Action)>, k: &str, v: &str) -> bool {
    let (Some(k), Some(a)) = (Key::parse(k), Action::parse(v.trim())) else { return false };
    list.retain(|b| b.0 != k);
    list.push((k, a));
    true
}

/// Split at the '=' that separates key and value; the key itself may be '='.
fn key_value(l: &str) -> Option<(&str, &str)> {
    let mut i = l.char_indices().skip(1).find(|c| c.1 == '=')?.0;
    if l[..i].ends_with('+') && l[i + 1..].starts_with('=') {
        i += 1;
    }
    Some((l[..i].trim(), l[i + 1..].trim()))
}

impl Default for Config {
    fn default() -> Self {
        let mut colors = [0u32; 256];
        colors[..16].copy_from_slice(&[
            0x242424, 0xf62b5a, 0x47b413, 0xe3c401, 0x24acd4, 0xf2affd, 0x13c299, 0xe6e6e6, 0x616161, 0xff4d51,
            0x35d450, 0xe9e836, 0x5dc5f8, 0xfeabf2, 0x24dfc4, 0xffffff,
        ]);
        let level = |i: u32| if i == 0 { 0 } else { i * 40 + 55 };
        for i in 0..216u32 {
            colors[16 + i as usize] = level(i / 36) << 16 | level(i / 6 % 6) << 8 | level(i % 6);
        }
        for i in 0..24u32 {
            colors[232 + i as usize] = (i * 10 + 8) * 0x010101;
        }
        let (mut keys, mut prefix_keys) = (Vec::new(), Vec::new());
        for (src, dst) in [(KEYS, &mut keys), (PREFIX_KEYS, &mut prefix_keys)] {
            for l in src.lines().filter(|l| !l.is_empty()) {
                let (k, v) = key_value(l).unwrap();
                let ok = bind(dst, k, v);
                debug_assert!(ok, "{l}");
            }
        }
        Config {
            shell: Vec::new(),
            login: false,
            term: "xterm-256color".into(),
            font: "monospace:size=18".into(),
            fallback_font: "Noto Sans Mono CJK JP".into(),
            maximized: true,
            size: (1000, 650),
            scrollback: 50_000,
            wheel_lines: 3,
            copy_on_select: true,
            alpha: 217,
            pal: Rc::new(Palette { colors, fg: 0xffffff, bg: 0x242424, cursor: None }),
            bar: BarPos::Top,
            bar_fg: 0xcdd6f4,
            bar_bg: 0x1e1e2e,
            accent: 0x89b4fa,
            border: 0x45475a,
            border_active: 0x89b4fa,
            prefix: Key::parse("Ctrl+a"),
            keys,
            prefix_keys,
        }
    }
}

pub fn default_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from);
    base.unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("gloomyterm/gloomyterm.ini")
}

impl Config {
    /// Load a file on top of the defaults. Bad lines are reported and skipped.
    pub fn load(path: &std::path::Path) -> Config {
        let mut c = Config::default();
        match std::fs::read_to_string(path) {
            Ok(text) => {
                for e in c.apply(&text) {
                    eprintln!("gloomyterm: {}: {e}", path.display());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("gloomyterm: {}: {e}", path.display()),
        }
        c
    }

    fn apply(&mut self, text: &str) -> Vec<String> {
        let (mut errors, mut section) = (Vec::new(), String::from("main"));
        for (n, l) in text.lines().enumerate() {
            let l = l.trim();
            // '#' only starts a comment at the beginning of a line.
            if l.is_empty() || l.starts_with("# ") || l == "#" || l.starts_with("##") {
                continue;
            }
            if l.len() > 2 && l.starts_with('[') && l.ends_with(']') {
                section = l[1..l.len() - 1].to_string();
            } else if key_value(l).and_then(|(k, v)| self.set(&section, k, v)).is_none() {
                errors.push(format!("line {}: invalid setting in [{section}]: {l}", n + 1));
            }
        }
        errors
    }

    fn set(&mut self, section: &str, k: &str, v: &str) -> Option<()> {
        let yes = || match v {
            "yes" | "true" => Some(true),
            "no" | "false" => Some(false),
            _ => None,
        };
        match (section, k) {
            ("main", "shell") => self.shell = v.split_whitespace().map(String::from).collect(),
            ("main", "login-shell") => self.login = yes()?,
            ("main", "term") => self.term = v.into(),
            ("main", "font") => self.font = v.into(),
            ("main", "fallback-font") => self.fallback_font = v.into(),
            ("main", "maximized") => self.maximized = yes()?,
            ("main", "window-size") => {
                let (w, h) = v.split_once('x')?;
                self.size = (w.parse().ok()?, h.parse().ok()?);
            }
            ("main", "scrollback") => self.scrollback = v.parse().ok()?,
            ("main", "wheel-lines") => self.wheel_lines = v.parse().ok()?,
            ("main", "copy-on-select") => self.copy_on_select = yes()?,
            ("main", "status") => {
                self.bar = match v {
                    "top" => BarPos::Top,
                    "bottom" => BarPos::Bottom,
                    "none" => BarPos::None,
                    _ => return None,
                }
            }
            ("colors", "alpha") => self.alpha = (v.parse::<f32>().ok()?.clamp(0.0, 1.0) * 255.0).round() as u8,
            ("colors", _) => {
                let c = parse_color(v)?;
                let p = Rc::make_mut(&mut self.pal);
                let digit = |s: &str| s.parse::<usize>().ok().filter(|i| *i < 8);
                match k {
                    "foreground" => p.fg = c,
                    "background" => p.bg = c,
                    "cursor" => p.cursor = Some(c),
                    "status-foreground" => self.bar_fg = c,
                    "status-background" => self.bar_bg = c,
                    "accent" => self.accent = c,
                    "border" => self.border = c,
                    "border-active" => self.border_active = c,
                    _ => {
                        let i = if let Some(n) = k.strip_prefix("regular") {
                            digit(n)?
                        } else if let Some(n) = k.strip_prefix("bright") {
                            digit(n)? + 8
                        } else {
                            k.parse::<u8>().ok()? as usize
                        };
                        p.colors[i] = c;
                    }
                }
            }
            ("keys", "prefix") => {
                self.prefix = if v == "none" { None } else { Some(Key::parse(v)?) };
                self.prefix_keys.retain(|b| b.1 != Action::SendPrefix);
                if let Some(p) = self.prefix {
                    self.prefix_keys.retain(|b| b.0 != p);
                    self.prefix_keys.push((p, Action::SendPrefix));
                }
            }
            ("keys", _) => bind(&mut self.keys, k, v).then_some(())?,
            ("prefix-keys", _) => bind(&mut self.prefix_keys, k, v).then_some(())?,
            _ => return None,
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_overrides() {
        let mut c = Config::default();
        let find = |c: &Config, m, s: char| c.prefix_keys.iter().find(|b| b.0 == Key::new(m, s as u32)).map(|b| b.1);
        assert_eq!(find(&c, 0, 'h'), Some(Action::Focus(Dir::Left)));
        assert_eq!(find(&c, SHIFT, 'H'), Some(Action::Resize(Dir::Left, 5)));
        assert_eq!(find(&c, SHIFT, '|'), Some(Action::SplitRight));
        let e = c.apply("# hi\nscrollback=10\nbogus=1\n[colors]\nalpha=1.0\nbright1=#010203\n[keys]\nprefix=Ctrl+b\nAlt+n=next-tab\nAlt+==zoom\n[prefix-keys]\nh=none\n");
        assert_eq!(e.len(), 1, "{e:?}");
        assert_eq!((c.scrollback, c.alpha, c.pal.colors[9]), (10, 255, 0x010203));
        assert_eq!(find(&c, 0, 'h'), Some(Action::None));
        assert_eq!(find(&c, CTRL, 'b'), Some(Action::SendPrefix));
        assert!(c.keys.contains(&(Key { mods: ALT, sym: '=' as u32 }, Action::Zoom)));
    }

    #[test]
    fn example_config_is_valid() {
        let e = Config::default().apply(include_str!("../gloomyterm.ini"));
        assert!(e.is_empty(), "{e:?}");
    }
}
