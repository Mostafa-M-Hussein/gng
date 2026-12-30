//! `gng squad tui` — a focused, Claude-Code-style dashboard for the squad.
//!
//! One screen, one prompt. The left sidebar is the *bucket* of agents (each with
//! a live state); the main pane is the focused agent's transcript, full-width,
//! exactly as if you'd opened Claude Code on that worktree. A single compose line
//! at the bottom talks to the focused agent (or, in broadcast mode, all of them).
//! Swap agents with number keys, Tab, or j/k; `↑/↓`, PgUp/PgDn and the mouse
//! wheel scroll the focused transcript. `d` toggles the main pane between the
//! agent's transcript and its diff; `g` shows the activity tree (turns →
//! thinking / replies / tool calls); `/` opens the command palette; `Ctrl+F`
//! finds text in the transcript (n/N step through matches).
//!
//! Reuses the engine's readers/writers (`squad::load_agents`, `chat::*`,
//! `master::*`, `squad_launch::*`) — the TUI is a face on the same state.
//!
//! Colors come from one [`Palette`], chosen once via `NO_COLOR` (→ colorless),
//! `GNG_THEME=dark|light|mono`, or `theme = <name>` in `~/.gng/config`.

use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crossterm::{
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
};

use super::chat;
use super::master;
use super::squad;
use super::squad_launch;

/// The active color scheme. Every draw path reads its colors through [`pal`],
/// so a single theme choice (or `NO_COLOR`) recolors the whole dashboard.
#[derive(Clone, Copy)]
struct Palette {
    red: Color,
    ink: Color,
    muted: Color,
    faint: Color,
    green: Color,
    blue: Color,
    amber: Color,
    accent: Color,
    code_bg: Color,
    code_fg: Color,
    avatars: [Color; 8],
}

impl Palette {
    /// Default dark scheme (the original hand-tuned colors).
    fn dark() -> Self {
        Palette {
            red: Color::Rgb(204, 17, 17),
            ink: Color::Rgb(230, 226, 218),
            muted: Color::Rgb(150, 150, 150),
            faint: Color::Rgb(105, 115, 125),
            green: Color::Rgb(46, 158, 91),
            blue: Color::Rgb(110, 168, 216),
            amber: Color::Rgb(224, 179, 65),
            accent: Color::Rgb(233, 161, 95),
            code_bg: Color::Rgb(30, 32, 38),
            code_fg: Color::Rgb(205, 214, 224),
            avatars: [
                Color::Rgb(110, 168, 216),
                Color::Rgb(224, 179, 65),
                Color::Rgb(46, 158, 91),
                Color::Rgb(198, 120, 221),
                Color::Rgb(233, 161, 95),
                Color::Rgb(86, 182, 194),
                Color::Rgb(224, 108, 117),
                Color::Rgb(152, 195, 121),
            ],
        }
    }

    /// Light-terminal scheme — darker inks, a paler code slab.
    fn light() -> Self {
        Palette {
            red: Color::Rgb(180, 30, 30),
            ink: Color::Rgb(40, 42, 48),
            muted: Color::Rgb(96, 100, 108),
            faint: Color::Rgb(140, 146, 154),
            green: Color::Rgb(30, 122, 70),
            blue: Color::Rgb(40, 110, 180),
            amber: Color::Rgb(168, 120, 20),
            accent: Color::Rgb(180, 100, 40),
            code_bg: Color::Rgb(236, 238, 242),
            code_fg: Color::Rgb(40, 42, 48),
            avatars: Palette::dark().avatars,
        }
    }

    /// Colorless scheme for `NO_COLOR` / `mono` — everything the terminal default.
    fn mono() -> Self {
        let r = Color::Reset;
        Palette {
            red: r,
            ink: r,
            muted: r,
            faint: r,
            green: r,
            blue: r,
            amber: r,
            accent: r,
            code_bg: r,
            code_fg: r,
            avatars: [r; 8],
        }
    }
}

/// Per-token overrides read from `~/.gng/theme.toml`. Every field optional, so a
/// user writes only what they want to change on top of a base preset.
#[derive(serde::Deserialize, Default)]
struct ThemeFile {
    base: Option<String>,
    ink: Option<String>,
    accent: Option<String>,
    red: Option<String>,
    muted: Option<String>,
    faint: Option<String>,
    green: Option<String>,
    blue: Option<String>,
    amber: Option<String>,
    code_bg: Option<String>,
    code_fg: Option<String>,
    avatars: Option<Vec<String>>,
}

/// Swappable so `/theme` can re-resolve live without restarting the TUI.
static THEME: std::sync::OnceLock<std::sync::RwLock<Palette>> = std::sync::OnceLock::new();

fn theme_cell() -> &'static std::sync::RwLock<Palette> {
    THEME.get_or_init(|| std::sync::RwLock::new(resolve_theme()))
}

/// The active palette (cheap: `Palette` is `Copy`).
fn pal() -> Palette {
    *theme_cell().read().unwrap()
}

/// Re-resolve the palette from `~/.gng/theme.toml` and swap it in live (so
/// `/theme` applies file edits without a restart).
fn reload_theme() {
    *theme_cell().write().unwrap() = resolve_theme();
}

/// True unless we're in the colorless (`NO_COLOR` / `mono`) scheme.
fn color_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none() && base_name() != "mono" && base_name() != "none"
}

/// Resolve the active palette: `NO_COLOR` → mono; otherwise the base preset from
/// `~/.gng/theme.toml` with that file's per-token overrides layered on top.
fn rgb(hex: u32) -> Color {
    Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// Built-in theme presets, selectable by name (like ZSH_THEME) and listed in the
/// `/theme` picker. dark/light/mono already live on Palette.
const THEME_NAMES: &[&str] = &[
    "dark",
    "light",
    "dracula",
    "nord",
    "gruvbox",
    "solarized-dark",
    "tokyo-night",
    "catppuccin",
    "one-dark",
    "monokai",
    "rose-pine",
    "mono",
];

impl Palette {
    fn dracula() -> Self {
        Palette {
            red: rgb(0xff5555),
            ink: rgb(0xf8f8f2),
            muted: rgb(0x6272a4),
            faint: rgb(0x44475a),
            green: rgb(0x50fa7b),
            blue: rgb(0x8be9fd),
            amber: rgb(0xf1fa8c),
            accent: rgb(0xbd93f9),
            code_bg: rgb(0x282a36),
            code_fg: rgb(0xf8f8f2),
            avatars: [
                rgb(0x8be9fd),
                rgb(0xf1fa8c),
                rgb(0x50fa7b),
                rgb(0xbd93f9),
                rgb(0xffb86c),
                rgb(0xff79c6),
                rgb(0xff5555),
                rgb(0x8be9fd),
            ],
        }
    }
    fn nord() -> Self {
        Palette {
            red: rgb(0xbf616a),
            ink: rgb(0xd8dee9),
            muted: rgb(0x7b88a1),
            faint: rgb(0x4c566a),
            green: rgb(0xa3be8c),
            blue: rgb(0x88c0d0),
            amber: rgb(0xebcb8b),
            accent: rgb(0x81a1c1),
            code_bg: rgb(0x2e3440),
            code_fg: rgb(0xe5e9f0),
            avatars: [
                rgb(0x88c0d0),
                rgb(0xebcb8b),
                rgb(0xa3be8c),
                rgb(0xb48ead),
                rgb(0xd08770),
                rgb(0x5e81ac),
                rgb(0xbf616a),
                rgb(0x8fbcbb),
            ],
        }
    }
    fn gruvbox() -> Self {
        Palette {
            red: rgb(0xfb4934),
            ink: rgb(0xebdbb2),
            muted: rgb(0xa89984),
            faint: rgb(0x665c54),
            green: rgb(0xb8bb26),
            blue: rgb(0x83a598),
            amber: rgb(0xfabd2f),
            accent: rgb(0xfe8019),
            code_bg: rgb(0x282828),
            code_fg: rgb(0xebdbb2),
            avatars: [
                rgb(0x83a598),
                rgb(0xfabd2f),
                rgb(0xb8bb26),
                rgb(0xd3869b),
                rgb(0xfe8019),
                rgb(0x8ec07c),
                rgb(0xfb4934),
                rgb(0x689d6a),
            ],
        }
    }
    fn solarized_dark() -> Self {
        Palette {
            red: rgb(0xdc322f),
            ink: rgb(0x93a1a1),
            muted: rgb(0x657b83),
            faint: rgb(0x586e75),
            green: rgb(0x859900),
            blue: rgb(0x268bd2),
            amber: rgb(0xb58900),
            accent: rgb(0xcb4b16),
            code_bg: rgb(0x002b36),
            code_fg: rgb(0x839496),
            avatars: [
                rgb(0x268bd2),
                rgb(0xb58900),
                rgb(0x859900),
                rgb(0x6c71c4),
                rgb(0xcb4b16),
                rgb(0x2aa198),
                rgb(0xdc322f),
                rgb(0xd33682),
            ],
        }
    }
    fn tokyo_night() -> Self {
        Palette {
            red: rgb(0xf7768e),
            ink: rgb(0xc0caf5),
            muted: rgb(0x565f89),
            faint: rgb(0x414868),
            green: rgb(0x9ece6a),
            blue: rgb(0x7aa2f7),
            amber: rgb(0xe0af68),
            accent: rgb(0xbb9af7),
            code_bg: rgb(0x1a1b26),
            code_fg: rgb(0xa9b1d6),
            avatars: [
                rgb(0x7aa2f7),
                rgb(0xe0af68),
                rgb(0x9ece6a),
                rgb(0xbb9af7),
                rgb(0xff9e64),
                rgb(0x7dcfff),
                rgb(0xf7768e),
                rgb(0x73daca),
            ],
        }
    }
    fn catppuccin() -> Self {
        Palette {
            red: rgb(0xf38ba8),
            ink: rgb(0xcdd6f4),
            muted: rgb(0xa6adc8),
            faint: rgb(0x585b70),
            green: rgb(0xa6e3a1),
            blue: rgb(0x89b4fa),
            amber: rgb(0xf9e2af),
            accent: rgb(0xcba6f7),
            code_bg: rgb(0x1e1e2e),
            code_fg: rgb(0xcdd6f4),
            avatars: [
                rgb(0x89b4fa),
                rgb(0xf9e2af),
                rgb(0xa6e3a1),
                rgb(0xcba6f7),
                rgb(0xfab387),
                rgb(0x94e2d5),
                rgb(0xf38ba8),
                rgb(0x89dceb),
            ],
        }
    }
    fn one_dark() -> Self {
        Palette {
            red: rgb(0xe06c75),
            ink: rgb(0xabb2bf),
            muted: rgb(0x828997),
            faint: rgb(0x5c6370),
            green: rgb(0x98c379),
            blue: rgb(0x61afef),
            amber: rgb(0xe5c07b),
            accent: rgb(0xc678dd),
            code_bg: rgb(0x282c34),
            code_fg: rgb(0xabb2bf),
            avatars: [
                rgb(0x61afef),
                rgb(0xe5c07b),
                rgb(0x98c379),
                rgb(0xc678dd),
                rgb(0xd19a66),
                rgb(0x56b6c2),
                rgb(0xe06c75),
                rgb(0x98c379),
            ],
        }
    }
    fn monokai() -> Self {
        Palette {
            red: rgb(0xf92672),
            ink: rgb(0xf8f8f2),
            muted: rgb(0x75715e),
            faint: rgb(0x49483e),
            green: rgb(0xa6e22e),
            blue: rgb(0x66d9ef),
            amber: rgb(0xe6db74),
            accent: rgb(0xfd971f),
            code_bg: rgb(0x272822),
            code_fg: rgb(0xf8f8f2),
            avatars: [
                rgb(0x66d9ef),
                rgb(0xe6db74),
                rgb(0xa6e22e),
                rgb(0xae81ff),
                rgb(0xfd971f),
                rgb(0xa1efe4),
                rgb(0xf92672),
                rgb(0xa6e22e),
            ],
        }
    }
    fn rose_pine() -> Self {
        Palette {
            red: rgb(0xeb6f92),
            ink: rgb(0xe0def4),
            muted: rgb(0x908caa),
            faint: rgb(0x6e6a86),
            green: rgb(0x9ccfd8),
            blue: rgb(0x31748f),
            amber: rgb(0xf6c177),
            accent: rgb(0xc4a7e7),
            code_bg: rgb(0x191724),
            code_fg: rgb(0xe0def4),
            avatars: [
                rgb(0x31748f),
                rgb(0xf6c177),
                rgb(0x9ccfd8),
                rgb(0xc4a7e7),
                rgb(0xebbcba),
                rgb(0xeb6f92),
                rgb(0x908caa),
                rgb(0xe0def4),
            ],
        }
    }
}

/// Resolve a theme name to a palette. None for unknown names.
fn named_palette(name: &str) -> Option<Palette> {
    Some(match name.trim().to_lowercase().as_str() {
        "dark" => Palette::dark(),
        "light" => Palette::light(),
        "mono" | "none" => Palette::mono(),
        "dracula" => Palette::dracula(),
        "nord" => Palette::nord(),
        "gruvbox" => Palette::gruvbox(),
        "solarized" | "solarized-dark" => Palette::solarized_dark(),
        "tokyo-night" | "tokyonight" => Palette::tokyo_night(),
        "catppuccin" | "mocha" => Palette::catppuccin(),
        "one-dark" | "onedark" => Palette::one_dark(),
        "monokai" => Palette::monokai(),
        "rose-pine" | "rosepine" => Palette::rose_pine(),
        _ => return None,
    })
}

/// Set the live palette to `name` (base preset + theme.toml overrides) without
/// writing to disk - used for live preview while scrolling the picker.
fn preview_theme(name: &str) {
    *theme_cell().write().unwrap() = resolve_theme_named(name);
}

/// Pure core of persist_theme_base: replace an existing `base = ...` line (or insert
/// one at the top), preserving any other lines (e.g. custom color overrides).
fn set_base_line(existing: &str, name: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut replaced = false;
    for line in existing.lines() {
        let t = line.trim_start();
        if t.starts_with("base") && t[4..].trim_start().starts_with('=') {
            out.push(format!("base = \"{name}\""));
            replaced = true;
        } else {
            out.push(line.to_string());
        }
    }
    if !replaced {
        out.insert(0, format!("base = \"{name}\""));
    }
    let mut body = out.join("\n");
    body.push('\n');
    body
}

/// Persist the chosen base into ~/.gng/theme.toml, keeping color overrides intact.
fn persist_theme_base(name: &str) -> Result<(), String> {
    let path = theme_file_path().ok_or("no home dir")?;
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let body = set_base_line(&existing, name);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&path, body).map_err(|e| e.to_string())
}

fn resolve_theme() -> Palette {
    resolve_theme_named(&base_name())
}

fn resolve_theme_named(base: &str) -> Palette {
    let mut pal = named_palette(base).unwrap_or_else(Palette::dark);
    if let Some(tf) = read_theme_file() {
        apply_theme_file(&mut pal, &tf);
    }
    pal
}

/// The base preset name: `GNG_THEME` env (quick override) → `~/.gng/theme.toml`
/// `base` → `~/.gng/config` `theme =` → "dark". Customization lives in the file.
fn base_name() -> String {
    if let Ok(t) = std::env::var("GNG_THEME") {
        return t.trim().to_lowercase();
    }
    if let Some(tf) = read_theme_file() {
        if let Some(b) = tf.base {
            return b.trim().to_lowercase();
        }
    }
    read_config_theme().unwrap_or_else(|| "dark".into())
}

fn theme_file_path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".gng").join("theme.toml"))
}

/// Parse `~/.gng/theme.toml`. On a syntax error, warn once and behave as if
/// absent (base preset only) — a broken file never blanks the dashboard.
fn read_theme_file() -> Option<ThemeFile> {
    let path = theme_file_path()?;
    let raw = std::fs::read_to_string(&path).ok()?;
    match toml::from_str::<ThemeFile>(&raw) {
        Ok(tf) => Some(tf),
        Err(_) => {
            // Silent: a raw-mode `eprintln!` would bleed onto the TUI. The
            // syntax error is surfaced to the user via the `/theme` toast.
            None
        }
    }
}

/// Layer a [`ThemeFile`]'s hex overrides onto `pal`. Unparseable hex on a token
/// is skipped (the base value stays); `avatars` fills all 8 slots by cycling.
/// Returns how many tokens were actually applied — used for `/theme` feedback.
fn apply_theme_file(pal: &mut Palette, tf: &ThemeFile) -> usize {
    let mut n = 0usize;
    let mut set = |slot: &mut Color, v: &Option<String>| {
        if let Some(s) = v {
            if let Some(c) = parse_hex(s) {
                *slot = c;
                n += 1;
            }
        }
    };
    set(&mut pal.ink, &tf.ink);
    set(&mut pal.accent, &tf.accent);
    set(&mut pal.red, &tf.red);
    set(&mut pal.muted, &tf.muted);
    set(&mut pal.faint, &tf.faint);
    set(&mut pal.green, &tf.green);
    set(&mut pal.blue, &tf.blue);
    set(&mut pal.amber, &tf.amber);
    set(&mut pal.code_bg, &tf.code_bg);
    set(&mut pal.code_fg, &tf.code_fg);
    if let Some(list) = &tf.avatars {
        let parsed: Vec<Color> = list.iter().filter_map(|s| parse_hex(s)).collect();
        if !parsed.is_empty() {
            for (i, slot) in pal.avatars.iter_mut().enumerate() {
                *slot = parsed[i % parsed.len()];
            }
            n += 1;
        }
    }
    n
}

/// `#rrggbb` (or bare `rrggbb`) → `Color::Rgb`. Exactly 6 hex digits, else None.
fn parse_hex(s: &str) -> Option<Color> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

fn read_config_theme() -> Option<String> {
    let cfg = std::fs::read_to_string(dirs::home_dir()?.join(".gng").join("config")).ok()?;
    for line in cfg.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("theme") {
            if let Some(v) = rest.trim_start().strip_prefix('=') {
                return Some(v.trim().trim_matches('"').to_lowercase());
            }
        }
    }
    None
}

/// A fully-commented starter `theme.toml` seeded with the current `dark` values,
/// written by `/theme` when no file exists yet — the in-UI "starter".
fn starter_theme_toml() -> String {
    let hex = |c: Color| match c {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        _ => "#000000".into(),
    };
    let d = Palette::dark();
    let av = d
        .avatars
        .iter()
        .map(|c| format!("\"{}\"", hex(*c)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "# ~/.gng/theme.toml - squad TUI colors.\n\
         #\n\
         # `base` picks a built-in theme by name, like ZSH_THEME. Presets:\n\
         #   dark  light  dracula  nord  gruvbox  solarized-dark  tokyo-night\n\
         #   catppuccin  one-dark  monokai  rose-pine  mono\n\
         # In the TUI, `/theme` opens a live preview picker.\n\
         base = \"dark\"\n\n\
         # Optional per-color overrides - uncomment any to customize ON TOP of the\n\
         # base preset. Values are #rrggbb.\n\
         # ink     = \"{}\"\n\
         # accent  = \"{}\"\n\
         # red     = \"{}\"\n\
         # muted   = \"{}\"\n\
         # faint   = \"{}\"\n\
         # green   = \"{}\"\n\
         # blue    = \"{}\"\n\
         # amber   = \"{}\"\n\
         # code_bg = \"{}\"\n\
         # code_fg = \"{}\"\n\
         # avatars = [{}]\n",
        hex(d.ink),
        hex(d.accent),
        hex(d.red),
        hex(d.muted),
        hex(d.faint),
        hex(d.green),
        hex(d.blue),
        hex(d.amber),
        hex(d.code_bg),
        hex(d.code_fg),
        av,
    )
}

/// `/theme` action: apply `~/.gng/theme.toml` live, or scaffold a starter if it
/// doesn't exist yet. Returns a clear status message for the toast — including a
/// syntax error or how many colors were applied — so it's never a silent no-op.
fn theme_reload_or_init() -> String {
    let Some(path) = theme_file_path() else {
        return "theme: no home dir".into();
    };
    if !path.exists() {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        return match std::fs::write(&path, starter_theme_toml()) {
            Ok(_) => {
                reload_theme();
                format!(
                    "created {} — edit the colors, then run /theme again",
                    path.display()
                )
            }
            Err(e) => format!("theme: couldn't write {}: {e}", path.display()),
        };
    }
    // Surface a TOML syntax error in the toast (stderr is hidden in the TUI).
    let raw = std::fs::read_to_string(&path).unwrap_or_default();
    if let Err(e) = toml::from_str::<ThemeFile>(&raw) {
        let msg = e.message();
        return format!("theme.toml has an error: {} — colors unchanged", msg);
    }
    reload_theme();
    // Report base + how many overrides took, so the user gets real feedback.
    let tf = read_theme_file().unwrap_or_default();
    let mut probe = Palette::dark();
    let applied = apply_theme_file(&mut probe, &tf);
    let base = base_name();
    if applied == 0 {
        format!("theme applied · base={base} · no color overrides in theme.toml")
    } else {
        format!("theme applied · base={base} · {applied} color(s) overridden")
    }
}

/// Stable avatar color for an agent name (hashed into the palette's avatars).
fn avatar_color(name: &str) -> Color {
    let h = name
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    pal().avatars[(h as usize) % pal().avatars.len()]
}

/// The badge glyph for an agent: its first alphanumeric char, uppercased.
fn avatar_initial(name: &str) -> char {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('?')
}

/// A stable, distinctive "profile" glyph for an agent — a little avatar face
/// picked by hashing the name. Single-width glyphs only, so the badge never
/// breaks the roster layout. Combined with [`avatar_color`], each agent gets a
/// recognizable colored token.
fn avatar_face(name: &str) -> char {
    const FACES: &[char] = &[
        '\u{25c9}', '\u{25d0}', '\u{25d1}', '\u{25d2}', '\u{25d3}', '\u{25c6}', '\u{25c8}',
        '\u{2605}', '\u{2726}', '\u{2756}', '\u{2b22}', '\u{272a}', '\u{25ce}', '\u{2b21}',
        '\u{25d5}', '\u{25d4}',
    ];
    let h = name.bytes().fold(2166136261u32, |acc, b| {
        (acc ^ b as u32).wrapping_mul(16777619)
    });
    FACES[(h as usize) % FACES.len()]
}

/// Sentinel the background `gng squad add` thread sends over `add_tx` on
/// success (real messages are error toasts). The NUL prefix guarantees it can
/// never collide with a genuine error string. On receipt the run loop launches
/// the freshly added member so adding an agent in the TUI actually starts it —
/// parity with `squad new`, which launches every agent it creates.
const ADD_OK: &str = "\u{0}add-ok";

/// Windows present in `current` but not in the pre-add `snapshot` — i.e. the
/// member(s) a completed `gng squad add` introduced, which the TUI then
/// launches. Pure so the Option semantics are unit-testable:
///   • `None`         → no add is in flight; launch nothing.
///   • `Some(&[])`    → an add into a previously empty squad; its one new member
///                      is launched (this is why the field is an Option, not a
///                      bare Vec — an empty snapshot must not mean "launch all").
///   • `Some(prev)`   → only windows absent from `prev`.
fn newly_added_windows(snapshot: Option<&[String]>, current: &[String]) -> Vec<String> {
    match snapshot {
        None => Vec::new(),
        Some(prev) => current
            .iter()
            .filter(|w| !prev.contains(w))
            .cloned()
            .collect(),
    }
}

/// `/` command palette entries. Keep names short — they map 1:1 to actions.
const SLASH: &[(&str, &str)] = &[
    ("run", "run the focused agent"),
    ("add", "add a new agent to the squad"),
    ("stop", "stop the focused agent"),
    ("diff", "show the focused agent's diff"),
    ("log", "show the focused agent's transcript"),
    ("broadcast", "send one message to every agent"),
    ("group", "show the live group chat board"),
    ("groups", "switch to another squad group"),
    ("safe", "run mode → plan only (agents propose)"),
    ("auto", "run mode → autonomous (agents apply)"),
    (
        "theme",
        "apply ~/.gng/theme.toml (edit that file to customize)",
    ),
    ("refresh", "reload state now"),
    ("quit", "exit the dashboard"),
];

/// What the main pane shows for the focused agent.
#[derive(PartialEq, Clone, Copy)]
enum Detail {
    Log,
    Diff,
    /// Indented activity tree — turns → thinking / replies / tool calls.
    Tree,
    /// The live group chat board (all members' posts) — reachable from any
    /// agent, no agent process required.
    Group,
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Normal,
    Insert,
    Broadcast,
    Slash,
    AddMember,
    /// Confirm creating a git repo (named) before adding the first agent.
    ConfirmInit,
    Search,
    /// The live theme-preview picker is open.
    ThemePicker,
    GroupPicker,
    /// The merge confirm/preview modal is open.
    MergeConfirm,
}

/// Which branch the merge lands on.
#[derive(Clone, Copy, PartialEq)]
enum MergeTarget {
    Base,
    Current,
}

/// State of the (async) semantic-conflict gate for the pending merge.
#[derive(Clone)]
enum SemanticState {
    Running,
    Clean,
    Conflicts(usize, String), // count, first reason
    Unavailable(String),
}

/// Outcome of a completed merge, shown in the modal until dismissed.
#[derive(Clone)]
struct MergeResult {
    ok: bool,
    lines: Vec<String>,
}

/// Everything the merge modal needs: the focused agent, the resolved preview,
/// and the receiver for the background semantic gate.
struct MergePreview {
    agent: squad::AgentRec,
    base: String,
    current: String,
    target: MergeTarget,
    commits: usize,
    textual_conflict: Option<usize>, // Some(k) = k conflicting files
    memories: usize,
    retire_dirty: bool,
    semantic: SemanticState,
    confirm_armed: bool, // second-y override after a semantic conflict
    result: Option<MergeResult>,
    rx: Option<tokio::sync::oneshot::Receiver<Result<(usize, Option<String>), String>>>,
    gate_ticks: usize, // loop ticks the gate has been running (timeout backstop)
}

/// ~loop ticks (≈400ms each) before a still-running gate is declared unavailable,
/// so `y` is never blocked forever on a hung/slow check (~20s).
const GATE_TIMEOUT_TICKS: usize = 50;

impl MergePreview {
    fn target_branch(&self) -> &str {
        match self.target {
            MergeTarget::Base => &self.base,
            MergeTarget::Current => &self.current,
        }
    }
}

/// A focused agent's live state, derived from status + escalations.
#[derive(Clone, Copy)]
enum State {
    Working,
    NeedsYou,
    Done,
    Failed,
    Idle,
    /// Work landed on another branch; the record is kept as a tombstone.
    Merged,
}

impl State {
    fn glyph(self) -> &'static str {
        match self {
            State::Working => "●",
            State::NeedsYou => "◆",
            State::Done => "✓",
            State::Failed => "✕",
            State::Idle => "○",
            State::Merged => "⋔",
        }
    }
    fn label(self) -> &'static str {
        match self {
            State::Working => "working",
            State::NeedsYou => "needs you",
            State::Done => "done",
            State::Failed => "failed",
            State::Idle => "idle",
            State::Merged => "merged",
        }
    }
    fn color(self) -> Color {
        match self {
            State::Working => pal().blue,
            State::NeedsYou => pal().amber,
            State::Done => pal().green,
            State::Failed => pal().red,
            State::Idle => pal().faint,
            State::Merged => pal().muted,
        }
    }
}

/// One rendered transcript element. Replacing the old flat `Vec<String>` lets
/// the renderer tell an agent reply (markdown) apart from transient status,
/// instead of sniffing the first character to pick a color.
#[derive(Clone, Debug, PartialEq)]
enum Tx {
    User(String),
    Reply(String),
    Status(String),
    Tool(String),
    Result { ok: bool },
}

/// Strip MCP tool identifiers from agent prose so raw tool names never reach the
/// user — for ANY MCP server, not just ours. Masks `mcp__server__tool`
/// tokens generically plus our friendly `code_*` / `doc_*` / `gng_run` names.
fn scrub_tool_names(text: &str) -> String {
    fn is_tool(core: &str) -> bool {
        if let Some(rest) = core.strip_prefix("mcp__") {
            return rest.contains("__");
        }
        if core == "gng_run" {
            return true;
        }
        if let Some(rest) = core
            .strip_prefix("code_")
            .or_else(|| core.strip_prefix("doc_"))
        {
            return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_lowercase() || c == '_');
        }
        false
    }
    text.split(' ')
        .map(|word| {
            let core = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
            if !core.is_empty() && is_tool(core) {
                let after = &word[word
                    .rfind(core)
                    .map(|i| i + core.len())
                    .unwrap_or(word.len())..];
                let tail: String = after.chars().filter(|c| ".,:;!?)".contains(*c)).collect();
                format!("{}{tail}", tool_server_label(core))
            } else {
                word.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Map a tool identifier -- a stream-json `tool_use` name like
/// `mcp__ganglia__code_grep`/`Bash`/`Read`, or a bare tool word from reply prose --
/// to a coarse server/bucket label. Never reveals the specific tool.
/// A friendly, plain-English gerund for a tool call, shown live in the
/// transcript. ganglia's `code_*` tools read as actions ("recalling memory",
/// "searching the code graph") rather than the raw MCP name or a bare server
/// label; non-ganglia tools fall back to their server label.
fn tool_action_label(name: &str, input: Option<&serde_json::Value>) -> String {
    let bare = name.strip_prefix("mcp__ganglia__").unwrap_or(name);
    if bare == "code_memory" {
        let action = input
            .and_then(|i| i.get("action"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return match action {
            "save" | "update" | "complete" => "remembering".into(),
            _ => "recalling memory".into(),
        };
    }
    if let Some(rest) = bare
        .strip_prefix("code_")
        .or_else(|| bare.strip_prefix("doc_"))
    {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
            return match bare {
                "code_build" => "building".into(),
                "code_test" => "running tests".into(),
                "code_grep" | "code_search" | "code_semantic_search" => {
                    "searching the code graph".into()
                }
                _ => "consulting the code graph".into(),
            };
        }
    }
    if bare == "gng_run" {
        return "consulting the code graph".into();
    }
    tool_server_label(name)
}

fn tool_server_label(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("mcp__") {
        return rest
            .split_once("__")
            .map(|(s, _)| s)
            .unwrap_or(rest)
            .to_string();
    }
    if name == "gng_run" {
        return "ganglia".into();
    }
    if let Some(rest) = name
        .strip_prefix("code_")
        .or_else(|| name.strip_prefix("doc_"))
    {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
            return "ganglia".into();
        }
    }
    match name {
        "Bash" | "BashOutput" | "KillShell" => "shell".into(),
        "Read" | "Grep" | "Glob" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "LS" => {
            "files".into()
        }
        _ => "tool".into(),
    }
}

const SPINNER: [char; 10] = ['⠇', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

fn git_installed() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn is_git_repo(path: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(path)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|o| o.status.success() && o.stdout.starts_with(b"true"))
        .unwrap_or(false)
}

fn default_repo_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(sanitize_branch)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "main".into())
}

fn sanitize_branch(name: &str) -> String {
    let mut out = String::new();
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/') {
            out.push(ch);
        } else if ch.is_whitespace() {
            out.push('-');
        }
    }
    out.trim_matches(|c| matches!(c, '-' | '/' | '.'))
        .to_string()
}

fn init_repo(path: &Path, branch: &str) -> Result<(), String> {
    let git = |args: &[&str]| -> Result<(), String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .output()
            .map_err(|e| format!("git failed to run: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    };
    git(&["init", "-q"])?;
    git(&[
        "-c",
        "user.email=squad@ganglia.local",
        "-c",
        "user.name=Ganglia Squad",
        "commit",
        "--allow-empty",
        "-q",
        "-m",
        "initial commit",
    ])?;
    let b = sanitize_branch(branch);
    if !b.is_empty() {
        let _ = git(&["branch", "-M", &b]);
    }
    Ok(())
}

struct App {
    repo: PathBuf,
    detail: Detail,
    mode: Mode,
    selected: usize,
    input: String,
    // slash palette
    slash_filter: String,
    slash_sel: usize,
    // snapshot
    session: String,
    run_mode: String,
    agents: Vec<squad::AgentRec>,
    escalations: Vec<master::Escalation>,
    squad_mode: master::Mode,
    // per-agent fleet rollup (tokens/cost/turns/files), keyed by window
    stats: BTreeMap<String, AgentStats>,
    // focused agent's detail (only the selected one is loaded — snapshot, not stream)
    detail_window: Option<String>,
    log_lines: Vec<Tx>,
    // a message just sent from here, echoed into the transcript until the
    // agent's own log catches up with it
    pending_echo: Option<String>,
    // focused agent's activity tree (built only while Detail::Tree is active)
    tree_lines: Vec<Line<'static>>,
    // group chat board lines (built when Detail::Group is active)
    group_lines: Vec<Line<'static>>,
    spinner_frame: usize,
    /// Set after a theme change so the draw loop does a full `terminal.clear()`
    /// — a light↔dark switch changes the background, which a diffed repaint
    /// alone can leave stale.
    force_clear: bool,
    diff_text: String,
    status: String,
    toast: Option<String>,
    // transcript/diff scroll-back: lines above the live tail (0 = follow bottom)
    scroll: usize,
    // find-in-transcript (Ctrl+F): query, current match, and a pending-jump flag
    search_query: String,
    search_idx: usize,
    search_jump: bool,
    // match count from the last render, so n/N can wrap without recomputing
    search_count: usize,
    // the merge confirm/preview modal, present only while Mode::MergeConfirm
    merge: Option<MergePreview>,
    // newer gng version available (from the cached update check), shown in header
    update: Option<String>,

    /// Agent task typed before we found there's no git repo; applied after init.
    pending_task: Option<String>,
    /// Background add/init failures surfaced into the toast line; a background
    /// success sends [`ADD_OK`] so we can auto-launch the freshly added member.
    add_tx: std::sync::mpsc::Sender<String>,
    add_rx: std::sync::mpsc::Receiver<String>,
    /// Roster window names snapshotted when an add was kicked off, so when it
    /// lands we can tell which member is new and launch just that one. `None`
    /// means no add is in flight — distinct from `Some(vec![])` (an add into an
    /// empty squad), which must still launch its one new member. Keeping it an
    /// Option stops a stray/duplicate `ADD_OK` from diffing against an empty set
    /// and relaunching the whole roster.
    pending_add: Option<Vec<String>>,

    theme_sel: usize,
    theme_saved_base: String,
    // discovered squad groups (sibling projects) + picker selection
    groups: Vec<PathBuf>,
    group_sel: usize,
    /// Cached git branch of the repo (refreshed on tick, shown in the header).
    branch: String,

    quit: bool,
    // newest chat-message timestamp already seen (drives message pings)
    last_msg_ts: i64,
}

impl App {
    fn new(repo: &Path) -> Self {
        let (add_tx, add_rx) = std::sync::mpsc::channel();
        App {
            repo: repo.to_path_buf(),
            detail: Detail::Log,
            mode: Mode::Normal,
            selected: 0,
            input: String::new(),
            slash_filter: String::new(),
            slash_sel: 0,
            session: String::new(),
            run_mode: String::new(),
            agents: Vec::new(),
            escalations: Vec::new(),
            squad_mode: master::Mode::Manual,
            stats: BTreeMap::new(),
            detail_window: None,
            log_lines: Vec::new(),
            pending_echo: None,
            tree_lines: Vec::new(),
            group_lines: Vec::new(),
            spinner_frame: 0,
            force_clear: false,
            diff_text: String::new(),
            status: String::new(),
            toast: None,
            scroll: 0,
            search_query: String::new(),
            search_idx: 0,
            search_jump: false,
            search_count: 0,
            merge: None,
            update: crate::update_check::cached_update(),
            pending_task: None,
            add_tx,
            add_rx,
            pending_add: None,
            theme_sel: 0,
            theme_saved_base: String::new(),
            groups: Vec::new(),
            group_sel: 0,
            branch: String::new(),
            quit: false,
            last_msg_ts: chat::load_messages(repo)
                .iter()
                .map(|m| m.ts)
                .max()
                .unwrap_or(0),
        }
    }

    /// WhatsApp-style ping: on any new inbound message (an agent post or a
    /// member joining) since we last looked, ring the terminal bell and toast
    /// who it's from — so you notice without watching the screen.
    fn notify_new_messages(&mut self) {
        let msgs = chat::load_messages(&self.repo);
        let newest = msgs.iter().map(|m| m.ts).max().unwrap_or(0);
        if newest <= self.last_msg_ts {
            return;
        }
        if let Some(m) = msgs
            .iter()
            .filter(|m| m.ts > self.last_msg_ts && m.from != "human")
            .last()
        {
            let snip: String = m.text.chars().take(48).collect();
            let who = if m.from == "system" {
                "squad".to_string()
            } else {
                format!("@{}", m.from)
            };
            self.toast = Some(format!("new · {who}: {snip}"));
            // terminal bell — the actual ping (visual/audible per terminal).
            use std::io::Write as _;
            let _ = write!(io::stdout(), "\u{7}");
            let _ = io::stdout().flush();
        }
        self.last_msg_ts = newest;
    }

    fn refresh(&mut self) {
        if let Ok((session, agents)) = squad::load_agents(&self.repo) {
            self.session = session;
            self.agents = agents;
        }
        if self.selected >= self.agents.len() && !self.agents.is_empty() {
            self.selected = self.agents.len() - 1;
        }
        self.escalations = master::load_escalations(&self.repo);
        self.squad_mode = master::squad_mode(&self.repo);
        self.branch = git_current_branch(&self.repo).unwrap_or_default();
        self.run_mode = {
            let m = squad_launch::run_mode(&self.repo);
            if m.is_empty() { "autonomous".into() } else { m }
        };
        self.stats = self
            .agents
            .iter()
            .map(|a| {
                let logpath = self
                    .repo
                    .join(".conductor")
                    .join("agents")
                    .join(format!("{}.log", a.window));
                let log = std::fs::read_to_string(&logpath).unwrap_or_default();
                (a.window.clone(), agent_stats(&log))
            })
            .collect();
        self.refresh_detail();
    }

    /// Derive an agent's headline state from its status + pending escalations.
    fn agent_state(&self, a: &squad::AgentRec) -> State {
        if a.merged_into.is_some() {
            return State::Merged;
        }
        let status = squad_launch::agent_status(&self.repo, &a.window);
        if self.escalations.iter().any(|e| e.agent == a.window) {
            State::NeedsYou
        } else if status.starts_with("running") {
            State::Working
        } else if status.starts_with("done") {
            State::Done
        } else if status.starts_with("failed") {
            State::Failed
        } else {
            State::Idle
        }
    }

    fn needs_you_count(&self) -> usize {
        self.agents
            .iter()
            .filter(|a| matches!(self.agent_state(a), State::NeedsYou))
            .count()
    }

    /// Refresh the focused agent's status + the active detail view (log or diff).
    fn refresh_detail(&mut self) {
        let Some((w, worktree)) = self
            .agents
            .get(self.selected)
            .map(|a| (a.window.clone(), a.worktree.clone()))
        else {
            self.detail_window = None;
            self.log_lines.clear();
            self.diff_text.clear();
            self.status.clear();
            return;
        };
        self.status = squad_launch::agent_status(&self.repo, &w);
        match self.detail {
            Detail::Log => {
                let logpath = self
                    .repo
                    .join(".conductor")
                    .join("agents")
                    .join(format!("{w}.log"));
                self.log_lines =
                    parse_stream(&std::fs::read_to_string(&logpath).unwrap_or_default());
                // Keep the just-sent message on screen until the agent's own
                // log contains it, then let the log be the single source.
                if let Some(p) = self.pending_echo.clone() {
                    if self
                        .log_lines
                        .iter()
                        .any(|t| matches!(t, Tx::User(s) if s.trim() == p.trim()))
                    {
                        self.pending_echo = None;
                    } else {
                        self.log_lines.push(Tx::User(p));
                    }
                }
            }
            Detail::Diff => {
                self.diff_text = git_diff(&worktree);
            }
            Detail::Tree => {
                let logpath = self
                    .repo
                    .join(".conductor")
                    .join("agents")
                    .join(format!("{w}.log"));
                self.tree_lines =
                    build_tree(&std::fs::read_to_string(&logpath).unwrap_or_default());
            }
            Detail::Group => {
                self.group_lines = build_group_lines(&self.repo);
            }
        }
        self.detail_window = Some(w);
    }

    fn selected_window(&self) -> Option<&str> {
        self.agents.get(self.selected).map(|a| a.window.as_str())
    }

    fn select(&mut self, idx: usize) {
        if idx < self.agents.len() {
            self.selected = idx;
            self.scroll = 0;
            // the echo belongs to the transcript we are leaving
            self.pending_echo = None;
            self.refresh_detail();
        }
    }

    fn next_agent(&mut self) {
        if !self.agents.is_empty() {
            self.selected = (self.selected + 1) % self.agents.len();
            self.scroll = 0;
            self.pending_echo = None;
            self.refresh_detail();
        }
    }

    fn prev_agent(&mut self) {
        if !self.agents.is_empty() {
            self.selected = (self.selected + self.agents.len() - 1) % self.agents.len();
            self.scroll = 0;
            self.pending_echo = None;
            self.refresh_detail();
        }
    }

    /// Jump to the next transcript match (wraps). `search_count` is the match
    /// total from the last render; navigation is a no-op until there's a match.
    fn search_next(&mut self) {
        if self.search_count > 0 {
            self.search_idx = (self.search_idx + 1) % self.search_count;
            self.search_jump = true;
        }
    }

    fn search_prev(&mut self) {
        if self.search_count > 0 {
            self.search_idx = (self.search_idx + self.search_count - 1) % self.search_count;
            self.search_jump = true;
        }
    }

    /// Leave search: drop the query (which clears the highlight) and follow the
    /// live tail again.
    fn exit_search(&mut self) {
        self.mode = Mode::Normal;
        self.search_query.clear();
        self.search_idx = 0;
        self.search_count = 0;
        self.search_jump = false;
    }

    /// Insert pasted text into whichever buffer the current mode is editing.
    /// Carriage returns become newlines rather than submitting the message —
    /// a pasted prompt is one message, however many lines it spans.
    fn paste(&mut self, text: &str) {
        let clean = text.replace("\r\n", "\n").replace('\r', "\n");
        match self.mode {
            Mode::Insert | Mode::Broadcast | Mode::AddMember | Mode::ConfirmInit => {
                self.input.push_str(&clean);
            }
            Mode::Search => {
                // A search is one line; keep the first.
                self.search_query
                    .push_str(clean.lines().next().unwrap_or_default());
                self.search_idx = 0;
                self.search_jump = true;
            }
            Mode::Slash => {
                self.slash_filter
                    .push_str(clean.lines().next().unwrap_or_default());
                self.slash_sel = 0;
            }
            // Nothing is being composed — pasting into the transcript is a
            // no-op rather than a surprise edit somewhere off-screen.
            _ => {}
        }
    }

    /// Send the compose buffer to the focused agent, or to every agent when
    /// `broadcast` is set. Posts to chat AND wakes the addressed agent(s).
    fn submit(&mut self, broadcast: bool) {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            self.input.clear();
            self.mode = Mode::Normal;
            return;
        }
        let to = if broadcast {
            "all".to_string()
        } else {
            self.selected_window().unwrap_or("all").to_string()
        };
        let msg = chat::new_message("human", &to, "message", &text, None);
        let _ = chat::append_message(&self.repo, &msg);
        // A merged agent has no worktree left to wake — broadcasts skip it.
        let targets: Vec<String> = if to == "all" {
            self.agents
                .iter()
                .filter(|a| a.merged_into.is_none())
                .map(|a| a.window.clone())
                .collect()
        } else {
            vec![to.clone()]
        };
        let mut launched = 0;
        for w in &targets {
            if squad_launch::run_agent(&self.repo, w, Some(&text)).is_ok() {
                launched += 1;
            }
        }
        self.toast = Some(if broadcast {
            format!("broadcast → {launched} agent(s)")
        } else {
            format!("sent → @{to}")
        });
        // Show it as yours immediately. The agent only writes the message into
        // its own transcript once it starts the turn, which can be seconds
        // away; until then the reply would otherwise look like it never left.
        self.pending_echo = Some(text);
        self.input.clear();
        self.mode = Mode::Normal;
        self.scroll = 0;
        self.refresh();
    }

    fn run_selected(&mut self) {
        if let Some(a) = self.agents.get(self.selected)
            && let Some(target) = a.merged_into.clone()
        {
            self.toast = Some(format!("@{} was merged → {target}", a.window));
            return;
        }
        if let Some(w) = self.selected_window().map(str::to_string) {
            match squad_launch::run_agent(&self.repo, &w, None) {
                Ok(_) => self.toast = Some(format!("running @{w}…")),
                Err(e) => self.toast = Some(format!("run failed: {e}")),
            }
            self.refresh();
        }
    }

    fn stop_selected(&mut self) {
        if let Some(w) = self.selected_window().map(str::to_string) {
            let _ = squad_launch::stop_agent(&self.repo, &w);
            self.toast = Some(format!("stopped @{w}"));
            self.refresh();
        }
    }

    /// Open the merge confirm/preview modal for the focused agent: assemble the
    /// instant git preview and kick off the async semantic gate.
    fn open_merge(&mut self) {
        let Some(a) = self.agents.get(self.selected).cloned() else {
            self.toast = Some("no agent to merge".into());
            return;
        };
        if let Some(target) = &a.merged_into {
            self.toast = Some(format!("@{} already merged → {target}", a.window));
            return;
        }
        if a.branch.is_empty() {
            self.toast = Some("agent has no branch to merge".into());
            return;
        }
        let base = super::default_base_branch(&self.repo);
        let current = git_current_branch(&self.repo).unwrap_or_else(|| base.clone());
        // Default target = base.
        let commits = git_commit_count(&self.repo, &base, &a.branch);
        let textual_conflict = git_textual_conflict(&self.repo, &base, &a.branch);
        let memories = self.agent_memory_count(&a);
        let retire_dirty = worktree_is_dirty(&a.worktree);
        self.merge = Some(MergePreview {
            agent: a,
            base,
            current,
            target: MergeTarget::Base,
            commits,
            textual_conflict,
            memories,
            retire_dirty,
            semantic: SemanticState::Running,
            confirm_armed: false,
            result: None,
            rx: None,
            gate_ticks: 0,
        });
        self.mode = Mode::MergeConfirm;
        self.respawn_gate();
    }

    /// (Re)launch the async semantic gate (`run_ci`) for the current target and
    /// stash its receiver — polled each event-loop tick.
    fn respawn_gate(&mut self) {
        let (repo, target, branch) = match self.merge.as_ref() {
            Some(mp) => (
                self.repo.clone(),
                mp.target_branch().to_string(),
                mp.agent.branch.clone(),
            ),
            None => return,
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let res = super::run_ci(&repo, &target, &branch)
                .await
                .map(|rep| {
                    (
                        rep.conflicts.len(),
                        rep.conflicts.first().map(|c| c.reason.clone()),
                    )
                })
                .map_err(|e| e.to_string());
            let _ = tx.send(res);
        });
        if let Some(mp) = self.merge.as_mut() {
            mp.rx = Some(rx);
            mp.semantic = SemanticState::Running;
            mp.gate_ticks = 0;
        }
    }

    /// Poll the semantic-gate result without blocking (called each loop tick).
    fn poll_merge(&mut self) {
        let Some(mp) = self.merge.as_mut() else {
            return;
        };
        if !matches!(mp.semantic, SemanticState::Running) {
            return;
        }
        let Some(rx) = mp.rx.as_mut() else { return };
        use tokio::sync::oneshot::error::TryRecvError;
        match rx.try_recv() {
            Ok(Ok((0, _))) => mp.semantic = SemanticState::Clean,
            Ok(Ok((k, reason))) => {
                mp.semantic = SemanticState::Conflicts(k, reason.unwrap_or_default())
            }
            Ok(Err(e)) => mp.semantic = SemanticState::Unavailable(e),
            Err(TryRecvError::Empty) => {
                mp.gate_ticks += 1;
                if mp.gate_ticks >= GATE_TIMEOUT_TICKS {
                    mp.semantic = SemanticState::Unavailable("timed out".into());
                }
            }
            Err(TryRecvError::Closed) => {
                mp.semantic = SemanticState::Unavailable("gate task ended".into())
            }
        }
    }

    /// Switch the merge target (base ↔ current): recompute the git preview and
    /// re-arm the gate.
    fn merge_set_target(&mut self, target: MergeTarget) {
        let (branch, agent_branch) = match self.merge.as_ref() {
            Some(mp) if mp.target != target => (
                match target {
                    MergeTarget::Base => mp.base.clone(),
                    MergeTarget::Current => mp.current.clone(),
                },
                mp.agent.branch.clone(),
            ),
            _ => return,
        };
        let commits = git_commit_count(&self.repo, &branch, &agent_branch);
        let textual = git_textual_conflict(&self.repo, &branch, &agent_branch);
        if let Some(mp) = self.merge.as_mut() {
            mp.target = target;
            mp.commits = commits;
            mp.textual_conflict = textual;
            mp.confirm_armed = false;
        }
        self.respawn_gate();
    }

    /// The `y` action: gated by textual/semantic state (see spec). Closes the
    /// modal when a result is already shown.
    fn merge_confirm(&mut self) {
        let (has_result, textual, sem, armed) = match self.merge.as_ref() {
            Some(mp) => (
                mp.result.is_some(),
                mp.textual_conflict.is_some(),
                mp.semantic.clone(),
                mp.confirm_armed,
            ),
            None => return,
        };
        if has_result {
            self.close_merge();
            return;
        }
        if textual {
            return; // git can't merge — blocked, must cancel
        }
        match sem {
            SemanticState::Running => return, // still checking
            SemanticState::Conflicts(..) if !armed => {
                if let Some(mp) = self.merge.as_mut() {
                    mp.confirm_armed = true;
                }
                return;
            }
            _ => {}
        }
        self.perform_merge();
    }

    /// Execute the confirmed merge into the chosen target, fold the agent's
    /// memory, retire it, and record the result for the modal.
    fn perform_merge(&mut self) {
        let (a, target_branch, is_base_target, current, commits) = match self.merge.as_ref() {
            Some(mp) => (
                mp.agent.clone(),
                mp.target_branch().to_string(),
                mp.target == MergeTarget::Base,
                mp.current.clone(),
                mp.commits,
            ),
            None => return,
        };
        let repo_str = self.repo.to_str().unwrap_or(".").to_string();
        let need_switch = is_base_target && current != target_branch;
        if need_switch {
            let sw = Command::new("git")
                .args(["-C", &repo_str, "checkout", &target_branch])
                .output();
            if sw.as_ref().map(|o| !o.status.success()).unwrap_or(true) {
                let err = sw
                    .ok()
                    .map(|o| first_stderr_line(&o.stderr))
                    .unwrap_or_default();
                self.set_merge_result(
                    false,
                    vec![format!("couldn't switch to {target_branch}: {err}")],
                );
                return;
            }
        }
        let m = Command::new("git")
            .args(["-C", &repo_str, "merge", "--no-edit", &a.branch])
            .output();
        if !matches!(&m, Ok(o) if o.status.success()) {
            let err = m
                .as_ref()
                .ok()
                .map(|o| first_stderr_line(&o.stderr))
                .unwrap_or_else(|| "merge failed".into());
            let _ = Command::new("git")
                .args(["-C", &repo_str, "merge", "--abort"])
                .output();
            if need_switch {
                let _ = Command::new("git")
                    .args(["-C", &repo_str, "checkout", &current])
                    .output();
            }
            self.set_merge_result(false, vec![format!("merge blocked: {err}")]);
            return;
        }
        if need_switch {
            let _ = Command::new("git")
                .args(["-C", &repo_str, "checkout", &current])
                .output();
        }
        let imported = self.fold_agent_memory(&a);
        let mut retired = false;
        if !a.worktree.is_empty() {
            retired = Command::new("git")
                .args(["-C", &repo_str, "worktree", "remove", &a.worktree])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
        }
        if retired && !a.branch.is_empty() {
            let _ = Command::new("git")
                .args(["-C", &repo_str, "branch", "-D", &a.branch])
                .output();
        }
        let _ = Command::new("git")
            .args(["-C", &repo_str, "worktree", "prune"])
            .output();
        if retired {
            // Keep the record, badged as merged, rather than dropping the agent
            // off the roster — what landed and where stays visible.
            let _ = squad::mark_merged(&self.repo, &a.window, &target_branch);
        }
        let mut lines = vec![format!("✓ {commits} commit(s) merged → {target_branch}")];
        if imported > 0 {
            lines.push(format!("⌥ {imported} memories folded in"));
        }
        lines.push(if retired {
            "∅ worktree + branch retired".into()
        } else {
            "worktree kept (uncommitted)".into()
        });
        self.set_merge_result(true, lines);
        self.toast = Some(format!("merged @{}", a.window));
        self.selected = 0;
        self.scroll = 0;
        self.refresh();
    }

    fn set_merge_result(&mut self, ok: bool, lines: Vec<String>) {
        if let Some(mp) = self.merge.as_mut() {
            mp.result = Some(MergeResult { ok, lines });
        }
    }

    fn close_merge(&mut self) {
        self.merge = None;
        self.mode = Mode::Normal;
    }

    /// Count the agent's engrams that would actually import (not already folded).
    fn agent_memory_count(&self, a: &squad::AgentRec) -> usize {
        let src = Path::new(&a.worktree)
            .file_name()
            .map(|n| n.to_string_lossy().to_string());
        let dest = self
            .repo
            .file_name()
            .map(|n| n.to_string_lossy().to_string());
        let (Some(src), Some(dest)) = (src, dest) else {
            return 0;
        };
        if src.is_empty() || src == dest {
            return 0;
        }
        let already = crate::recall_cli::imported_src_ids(&dest);
        crate::local_memory::load_all(&src)
            .unwrap_or_default()
            .iter()
            .filter(|e| !already.contains(&e.id))
            .count()
    }

    /// Import the merged agent's local memory ganglion into this project's,
    /// stamping provenance — so master retains what the member discovered.
    /// Returns the number of engrams imported.
    fn fold_agent_memory(&self, a: &squad::AgentRec) -> usize {
        let src = Path::new(&a.worktree)
            .file_name()
            .map(|n| n.to_string_lossy().to_string());
        let dest = self
            .repo
            .file_name()
            .map(|n| n.to_string_lossy().to_string());
        let (Some(src), Some(dest)) = (src, dest) else {
            return 0;
        };
        if src.is_empty() || src == dest {
            return 0;
        }
        let entries = crate::local_memory::load_all(&src).unwrap_or_default();
        if entries.is_empty() {
            return 0;
        }
        crate::recall_cli::import_entries(&src, &dest, &entries)
            .map(|(i, _)| i)
            .unwrap_or(0)
    }

    /// Add a new member to the squad without leaving the dashboard. Runs
    /// `gng squad add [task]` in the background (it creates a worktree and
    /// indexes the graph, which takes a few seconds); the idle refresh picks
    /// the new member up once it lands. Empty task -> master derives one.
    /// Open the live theme-preview picker (writes a starter theme.toml if missing).
    fn open_theme_picker(&mut self) {
        let _ = theme_reload_or_init();
        self.theme_saved_base = base_name();
        self.theme_sel = THEME_NAMES
            .iter()
            .position(|n| *n == self.theme_saved_base)
            .unwrap_or(0);
        preview_theme(THEME_NAMES[self.theme_sel]);
        self.mode = Mode::ThemePicker;
    }

    fn theme_move(&mut self, down: bool) {
        let n = THEME_NAMES.len();
        self.theme_sel = if down {
            (self.theme_sel + 1) % n
        } else {
            (self.theme_sel + n - 1) % n
        };
        preview_theme(THEME_NAMES[self.theme_sel]);
        self.force_clear = true;
    }

    fn theme_pick(&mut self) {
        let name = THEME_NAMES[self.theme_sel];
        let msg = match persist_theme_base(name) {
            Ok(()) => format!("theme applied: {name}"),
            Err(e) => format!("theme set to {name} (not saved: {e})"),
        };
        reload_theme();
        self.force_clear = true;
        self.mode = Mode::Normal;
        self.toast = Some(format!("{msg} \u{2014} applied live"));
    }

    fn theme_cancel(&mut self) {
        // Nothing written; re-resolve from disk to drop the live preview.
        reload_theme();
        self.force_clear = true;
        self.mode = Mode::Normal;
    }

    /// Open the group switcher: discover sibling squads and show a picker.
    fn open_group_picker(&mut self) {
        self.groups = discover_groups(&self.repo);
        self.group_sel = 0; // current group is always first
        self.mode = Mode::GroupPicker;
    }

    fn group_move(&mut self, down: bool) {
        let n = self.groups.len();
        if n == 0 {
            return;
        }
        self.group_sel = if down {
            (self.group_sel + 1) % n
        } else {
            (self.group_sel + n - 1) % n
        };
    }

    /// Switch the dashboard to the selected group (re-points repo + reloads).
    fn group_pick(&mut self) {
        if let Some(p) = self.groups.get(self.group_sel).cloned() {
            if p != self.repo {
                self.repo = p;
                self.selected = 0;
                self.scroll = 0;
                self.detail = Detail::Log;
                self.refresh();
                let name = self
                    .repo
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("group")
                    .to_string();
                self.toast = Some(format!("switched to group: {name}"));
                self.force_clear = true;
            }
        }
        self.mode = Mode::Normal;
    }

    fn add_member(&mut self) {
        let task = self.input.trim().to_string();
        self.input.clear();
        self.mode = Mode::Normal;
        if !git_installed() {
            self.toast = Some("git is not installed - install it to run agents".into());
            return;
        }
        if !is_git_repo(&self.repo) {
            self.pending_task = Some(task);
            self.input = default_repo_name(&self.repo);
            self.mode = Mode::ConfirmInit;
            return;
        }
        self.spawn_add(&task);
    }

    /// Create a git repo here (git init + first commit), then add the pending agent.
    fn confirm_init(&mut self) {
        let name = self.input.trim().to_string();
        self.input.clear();
        self.mode = Mode::Normal;
        match init_repo(&self.repo, &name) {
            Ok(()) => {
                self.toast = Some("initialized a git repo - adding agent...".into());
                let task = self.pending_task.take().unwrap_or_default();
                self.refresh();
                self.spawn_add(&task);
            }
            Err(e) => {
                self.pending_task = None;
                self.toast = Some(format!("couldn't create repo: {e}"));
            }
        }
    }

    /// Spawn `gng squad add [task]`, surfacing a real failure (exit code / stderr)
    /// through the background channel instead of swallowing it. On success the
    /// thread sends [`ADD_OK`] so the run loop auto-launches the new member.
    fn spawn_add(&mut self, task: &str) {
        // Snapshot the roster now so [`launch_added_members`] can diff against it
        // and launch only the member(s) this add introduces.
        self.pending_add = Some(self.agents.iter().map(|a| a.window.clone()).collect());
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("gng"));
        let mut cmd = Command::new(exe);
        cmd.arg("squad").arg("add");
        if !task.is_empty() {
            cmd.arg(task);
        }
        cmd.current_dir(&self.repo)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        match cmd.spawn() {
            Ok(mut child) => {
                let tx = self.add_tx.clone();
                std::thread::spawn(move || {
                    let mut err = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        use std::io::Read;
                        let _ = se.read_to_string(&mut err);
                    }
                    match child.wait() {
                        Ok(st) if st.success() => {
                            let _ = tx.send(ADD_OK.to_string());
                        }
                        Ok(st) => {
                            let msg = err
                                .lines()
                                .map(|l| l.trim())
                                .rfind(|l| !l.is_empty())
                                .map(|l| l.to_string())
                                .unwrap_or_else(|| format!("gng squad add exited with {st}"));
                            let _ = tx.send(format!("add failed: {msg}"));
                        }
                        Err(e) => {
                            let _ = tx.send(format!("add failed: {e}"));
                        }
                    }
                });
                self.toast = Some(if task.is_empty() {
                    "adding an agent - master will pick its task...".into()
                } else {
                    format!("adding agent: {task}...")
                });
            }
            Err(e) => self.toast = Some(format!("add failed: {e}")),
        }
    }

    /// A background `gng squad add` has landed: launch whatever member(s) it
    /// added (roster now minus the pre-add snapshot) so an added agent actually
    /// starts working — parity with `squad new`. Only members that are genuinely
    /// new and not already running are launched, so a spurious/duplicate signal
    /// or a member the master already started is a no-op.
    fn launch_added_members(&mut self) {
        // No add in flight → a stray/duplicate signal; do nothing (never diff
        // against an empty set, which would relaunch the whole roster).
        let snapshot = self.pending_add.take();
        if snapshot.is_none() {
            return;
        }
        self.refresh();
        let current: Vec<String> = self.agents.iter().map(|a| a.window.clone()).collect();
        let fresh = newly_added_windows(snapshot.as_deref(), &current);
        if fresh.is_empty() {
            return;
        }
        let mut launched: Vec<String> = Vec::new();
        for w in &fresh {
            // Don't relaunch a member the master (or a prior tick) already started.
            if squad_launch::agent_status(&self.repo, w).starts_with("running") {
                continue;
            }
            match squad_launch::run_agent(&self.repo, w, None) {
                Ok(_) => launched.push(w.clone()),
                Err(e) => self.toast = Some(format!("added @{w}, but launch failed: {e}")),
            }
        }
        // Focus the first newly added member (launched or not) so the user sees it.
        if let Some(first) = fresh.first() {
            if let Some(idx) = self.agents.iter().position(|a| &a.window == first) {
                self.selected = idx;
            }
        }
        if let Some(first) = launched.first() {
            self.toast = Some(if launched.len() == 1 {
                format!("added @{first} — running…")
            } else {
                format!("added {} members — running…", launched.len())
            });
        }
        self.refresh();
    }

    fn slash_matches(&self) -> Vec<(&'static str, &'static str)> {
        SLASH
            .iter()
            .filter(|(n, _)| n.starts_with(self.slash_filter.as_str()))
            .copied()
            .collect()
    }

    fn run_slash(&mut self) {
        let matches = self.slash_matches();
        let Some((name, _)) = matches.get(self.slash_sel).copied() else {
            self.mode = Mode::Normal;
            return;
        };
        self.mode = Mode::Normal;
        self.slash_filter.clear();
        self.slash_sel = 0;
        match name {
            "run" => self.run_selected(),
            "add" => {
                self.mode = Mode::AddMember;
                self.input.clear();
            }
            "stop" => self.stop_selected(),
            "diff" => {
                self.detail = Detail::Diff;
                self.refresh_detail();
            }
            "log" => {
                self.detail = Detail::Log;
                self.refresh_detail();
            }
            "broadcast" => {
                self.mode = Mode::Broadcast;
                self.input.clear();
            }
            "group" => {
                self.detail = Detail::Group;
                self.scroll = 0;
                self.refresh_detail();
            }
            "groups" => self.open_group_picker(),
            "safe" => {
                let _ = squad_launch::set_run_mode(&self.repo, "safe");
                self.run_mode = "safe".into();
                self.toast = Some("run mode → safe (plan only)".into());
            }
            "auto" => {
                let _ = squad_launch::set_run_mode(&self.repo, "autonomous");
                self.run_mode = "autonomous".into();
                self.toast = Some("run mode → autonomous".into());
            }
            "theme" => self.open_theme_picker(),
            "refresh" => self.refresh(),
            "quit" => self.quit = true,
            _ => {}
        }
    }
}

struct TermGuard;
impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
    }
}

pub async fn run(repo: &Path) -> Result<()> {
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        eprintln!(
            "`gng squad tui` needs an interactive terminal.\n\
             Run it in your terminal, or use `gng squad new --no-launch` and the desktop app."
        );
        return Ok(());
    }
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        prev_hook(info);
    }));

    enable_raw_mode()?;
    // Bracketed paste: without it a pasted block arrives as a stream of key
    // events, so its first newline submits the buffer and the rest of the paste
    // lands in a fresh, empty compose line — the text looks like it vanished.
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let _guard = TermGuard;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    // Refresh the version cache in the background (non-blocking, 24h-throttled);
    // a newer version landing mid-session is picked up on the idle tick below.
    crate::update_check::spawn_check();

    let mut app = App::new(repo);
    app.refresh();

    while !app.quit {
        app.poll_merge(); // fold in the async semantic-gate result if it's ready
        while let Ok(msg) = app.add_rx.try_recv() {
            if msg == ADD_OK {
                app.launch_added_members();
            } else {
                app.toast = Some(msg);
            }
        }
        if app.force_clear {
            terminal.clear()?;
            app.force_clear = false;
        }
        terminal.draw(|f| draw(f, &mut app))?;
        if event::poll(Duration::from_millis(400))? {
            // Drain everything already queued before redrawing. Typing fast (or
            // pasting, which crossterm may still split into many events on
            // terminals without bracketed paste) otherwise costs one full
            // repaint per keystroke, and the input visibly trails the keyboard.
            let mut drained = 0;
            loop {
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        handle_key(&mut app, key.code, key.modifiers);
                    }
                    Event::Mouse(me) => handle_mouse(&mut app, me),
                    Event::Paste(text) => app.paste(&text),
                    _ => {}
                }
                drained += 1;
                if app.quit || drained >= 512 || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        } else {
            app.spinner_frame = app.spinner_frame.wrapping_add(1);
            app.refresh();
            app.notify_new_messages();
            app.update = crate::update_check::cached_update();
        }
    }
    Ok(())
}

fn handle_key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    match app.mode {
        Mode::Insert | Mode::Broadcast => match code {
            KeyCode::Esc => {
                app.input.clear();
                app.mode = Mode::Normal;
            }
            KeyCode::Enter => {
                let broadcast = app.mode == Mode::Broadcast;
                app.submit(broadcast);
            }
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Char(c) => app.input.push(c),
            _ => {}
        },
        Mode::AddMember => match code {
            KeyCode::Esc => {
                app.input.clear();
                app.mode = Mode::Normal;
            }
            KeyCode::Enter => app.add_member(),
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Char(c) => app.input.push(c),
            _ => {}
        },
        Mode::ConfirmInit => match code {
            KeyCode::Esc => {
                app.input.clear();
                app.pending_task = None;
                app.mode = Mode::Normal;
            }
            KeyCode::Enter => app.confirm_init(),
            KeyCode::Backspace => {
                app.input.pop();
            }
            KeyCode::Char(c) => app.input.push(c),
            _ => {}
        },
        Mode::ThemePicker => match code {
            KeyCode::Esc | KeyCode::Char('q') => app.theme_cancel(),
            KeyCode::Enter => app.theme_pick(),
            KeyCode::Up | KeyCode::Char('k') => app.theme_move(false),
            KeyCode::Down | KeyCode::Char('j') => app.theme_move(true),
            _ => {}
        },
        Mode::GroupPicker => match code {
            KeyCode::Esc | KeyCode::Char('q') => app.mode = Mode::Normal,
            KeyCode::Enter => app.group_pick(),
            KeyCode::Up | KeyCode::Char('k') => app.group_move(false),
            KeyCode::Down | KeyCode::Char('j') => app.group_move(true),
            _ => {}
        },
        Mode::Slash => match code {
            KeyCode::Esc => {
                app.mode = Mode::Normal;
                app.slash_filter.clear();
                app.slash_sel = 0;
            }
            KeyCode::Enter => app.run_slash(),
            KeyCode::Up => app.slash_sel = app.slash_sel.saturating_sub(1),
            KeyCode::Down => {
                let n = app.slash_matches().len();
                if n > 0 {
                    app.slash_sel = (app.slash_sel + 1).min(n - 1);
                }
            }
            KeyCode::Backspace => {
                app.slash_filter.pop();
                app.slash_sel = 0;
            }
            KeyCode::Char(c) => {
                app.slash_filter.push(c);
                app.slash_sel = 0;
            }
            _ => {}
        },
        Mode::Search => match code {
            KeyCode::Esc => app.exit_search(),
            KeyCode::Enter => {
                // Confirm: keep the query + highlight; n/N navigate from Normal.
                if app.search_query.is_empty() {
                    app.exit_search();
                } else {
                    app.mode = Mode::Normal;
                }
            }
            KeyCode::Down => app.search_next(),
            KeyCode::Up => app.search_prev(),
            KeyCode::Backspace => {
                app.search_query.pop();
                app.search_idx = 0;
                app.search_jump = true;
            }
            KeyCode::Char(c) => {
                app.search_query.push(c);
                app.search_idx = 0;
                app.search_jump = true;
            }
            _ => {}
        },
        Mode::Normal => match code {
            KeyCode::Char('q') => app.quit = true,
            KeyCode::Char('c') if mods.contains(KeyModifiers::CONTROL) => app.quit = true,
            // Ctrl+F opens find-in-transcript (/ stays the command palette)
            KeyCode::Char('f') if mods.contains(KeyModifiers::CONTROL) => {
                app.mode = Mode::Search;
                app.search_query.clear();
                app.search_idx = 0;
                app.search_jump = true;
            }
            // Esc clears an active search highlight and follows the tail again
            KeyCode::Esc if !app.search_query.is_empty() => app.exit_search(),
            // n/N step through matches once a search is active
            KeyCode::Char('n') if !app.search_query.is_empty() => app.search_next(),
            KeyCode::Char('N') if !app.search_query.is_empty() => app.search_prev(),
            // number keys jump straight to that agent (1-based, matches sidebar)
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as usize) - ('1' as usize);
                app.select(idx);
            }
            KeyCode::Char('/') => {
                app.mode = Mode::Slash;
                app.slash_filter.clear();
                app.slash_sel = 0;
            }
            KeyCode::Tab | KeyCode::Char('j') => app.next_agent(),
            KeyCode::BackTab | KeyCode::Char('k') => app.prev_agent(),
            // scroll the focused transcript/diff (0 = follow the live tail)
            KeyCode::Up => app.scroll = app.scroll.saturating_add(1),
            KeyCode::Down => app.scroll = app.scroll.saturating_sub(1),
            KeyCode::PageUp => app.scroll = app.scroll.saturating_add(10),
            KeyCode::PageDown => app.scroll = app.scroll.saturating_sub(10),
            KeyCode::Home => app.scroll = usize::MAX, // clamped to top on next draw
            KeyCode::End => app.scroll = 0,
            KeyCode::Enter | KeyCode::Char('i') => app.mode = Mode::Insert,
            KeyCode::Char('b') => {
                app.mode = Mode::Broadcast;
                app.input.clear();
            }
            KeyCode::Char('a') => {
                app.mode = Mode::AddMember;
                app.input.clear();
            }
            KeyCode::Char('d') => {
                app.detail = match app.detail {
                    Detail::Log => Detail::Diff,
                    Detail::Diff | Detail::Tree | Detail::Group => Detail::Log,
                };
                app.scroll = 0;
                app.refresh_detail();
            }
            KeyCode::Char('g') => {
                // Toggle the activity-tree view against the transcript.
                app.detail = match app.detail {
                    Detail::Tree => Detail::Log,
                    _ => Detail::Tree,
                };
                app.scroll = 0;
                app.refresh_detail();
            }
            KeyCode::Char('G') => {
                // Toggle the live group chat board against the transcript.
                app.detail = match app.detail {
                    Detail::Group => Detail::Log,
                    _ => Detail::Group,
                };
                app.scroll = 0;
                app.refresh_detail();
            }
            KeyCode::Char('P') => app.open_group_picker(),
            KeyCode::Char('r') => app.run_selected(),
            KeyCode::Char('s') => app.stop_selected(),
            KeyCode::Char('m') => app.open_merge(),
            _ => {}
        },
        Mode::MergeConfirm => {
            // Once a result is shown, any key closes the modal.
            let showing_result = app
                .merge
                .as_ref()
                .map(|m| m.result.is_some())
                .unwrap_or(true);
            if showing_result {
                app.close_merge();
                return;
            }
            match code {
                KeyCode::Esc | KeyCode::Char('n') => app.close_merge(),
                KeyCode::Char('y') | KeyCode::Enter => app.merge_confirm(),
                KeyCode::Left | KeyCode::Char('h') => app.merge_set_target(MergeTarget::Base),
                KeyCode::Right | KeyCode::Char('l') => app.merge_set_target(MergeTarget::Current),
                KeyCode::Char('v') => app.respawn_gate(),
                _ => {}
            }
        }
    }
}

/// Resolve a scroll-back offset against the content into a visible line range.
/// `scroll` counts lines above the live tail (0 = follow the bottom). Returns
/// `(start, end, clamped_scroll)` — a half-open slice `[start, end)` of at most
/// `inner_h` lines, plus the offset clamped so it can never point past the top.
/// Vertical scroll offset (in wrapped *rows*) for a transcript of `total_rows`
/// wrapped rows shown in a `view_h`-row viewport. `scroll_from_tail` is how many
/// rows the user has scrolled up from the live bottom (0 = follow the tail).
/// Returns (offset_from_top, clamped_scroll): offset feeds `Paragraph::scroll`,
/// clamped_scroll is persisted so keys stay in range. Pinning to the tail (the
/// max offset) keeps the NEWEST rows visible even when lines wrap — the whole
/// point of counting rows instead of logical lines.
fn scroll_offset(total_rows: usize, view_h: usize, scroll_from_tail: usize) -> (u16, usize) {
    let max_off = total_rows.saturating_sub(view_h);
    let scroll = scroll_from_tail.min(max_off);
    let offset = (max_off - scroll).min(u16::MAX as usize) as u16;
    (offset, scroll)
}

/// Rows-from-tail that brings a target line — ending at wrapped row `row_end`
/// (1-based count of rows through and including it) — into view with a few rows
/// of context below, for find-in-transcript jumps.
fn scroll_target(total_rows: usize, view_h: usize, row_end: usize) -> usize {
    let max_off = total_rows.saturating_sub(view_h);
    let context = 3usize;
    let desired = row_end.saturating_sub(view_h.saturating_sub(context));
    let offset = desired.min(max_off);
    max_off - offset
}

/// Exact number of wrapped rows `lines` occupy at `width` columns — ratatui's own
/// word-wrapping, so it matches what `Paragraph` renders (feature
/// `unstable-rendered-line-info`). Falls back to the line count when width is 0.
fn measure_rows(lines: &[Line<'static>], width: usize) -> usize {
    if width == 0 {
        return lines.len();
    }
    Paragraph::new(lines.to_vec())
        .wrap(Wrap { trim: false })
        .line_count(width as u16)
}

/// Case-insensitive substring match — the find-in-transcript + roster predicate.
fn matches_query(hay: &str, needle: &str) -> bool {
    !needle.is_empty() && hay.to_lowercase().contains(&needle.to_lowercase())
}

/// Plain text of a rendered line (all span contents concatenated).
fn line_text(l: &Line) -> String {
    l.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// Collapse runs of blank *separator* lines to a single blank so the
/// height-constrained transcript doesn't waste rows where a reply's trailing
/// gap meets the next event's leading gap. A blank is a separator only when it
/// is empty AND carries no background — code-slab blanks (which set `code_bg`)
/// are meaningful and always kept.
fn collapse_blank_runs(lines: Vec<Line<'static>>) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::with_capacity(lines.len());
    let mut prev_blank = false;
    for l in lines {
        let blank = l.style.bg.is_none() && line_text(&l).trim().is_empty();
        if blank && prev_blank {
            continue;
        }
        prev_blank = blank;
        out.push(l);
    }
    out
}

/// Mouse wheel scrolls the focused transcript/diff, same axis as Up/Down.
fn handle_mouse(app: &mut App, me: MouseEvent) {
    match me.kind {
        MouseEventKind::ScrollUp => app.scroll = app.scroll.saturating_add(3),
        MouseEventKind::ScrollDown => app.scroll = app.scroll.saturating_sub(3),
        _ => {}
    }
}

/// First non-empty line of a command's stderr, for compact error toasts.
fn first_stderr_line(stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Commits on `branch` not yet in `target` (`git rev-list --count target..branch`).
fn git_commit_count(repo: &Path, target: &str, branch: &str) -> usize {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-list", "--count", &format!("{target}..{branch}")])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<usize>()
                .ok()
        })
        .unwrap_or(0)
}

/// Textual merge check via `git merge-tree --write-tree` (git ≥2.38): exit 0 =
/// clean → None; non-zero = conflict → Some(k) conflicting paths (≥1). Returns
/// None when the check can't run (older git); the real `git merge` at confirm
/// time still aborts on any conflict, so this is a preview hint only.
fn git_textual_conflict(repo: &Path, target: &str, branch: &str) -> Option<usize> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["merge-tree", "--write-tree", "--name-only", target, branch])
        .output()
        .ok()?;
    if out.status.success() {
        return None;
    }
    // On conflict the first stdout line is the tree oid; the rest are paths.
    let s = String::from_utf8_lossy(&out.stdout);
    let k = s.lines().skip(1).filter(|l| !l.trim().is_empty()).count();
    Some(k.max(1))
}

/// Whether a worktree has uncommitted changes (`git status --porcelain`).
fn worktree_is_dirty(worktree: &str) -> bool {
    if worktree.is_empty() {
        return false;
    }
    Command::new("git")
        .args(["-C", worktree, "status", "--porcelain"])
        .output()
        .ok()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false)
}

/// The branch currently checked out in `repo` (`git rev-parse --abbrev-ref HEAD`).
fn git_current_branch(repo: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// `git -C <worktree> diff` (uncommitted changes), trimmed to a sane cap.
fn git_diff(worktree: &str) -> String {
    let out = Command::new("git")
        .args(["-C", worktree, "--no-pager", "diff", "--stat", "HEAD"])
        .output();
    let stat = out
        .as_ref()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let full = Command::new("git")
        .args(["-C", worktree, "--no-pager", "diff", "HEAD"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    let body: String = full.lines().take(400).collect::<Vec<_>>().join("\n");
    if stat.trim().is_empty() && body.trim().is_empty() {
        "no uncommitted changes".to_string()
    } else {
        format!("{stat}\n{body}")
    }
}

/// stream-json log → readable transcript (assistant text + tool calls + result).
fn parse_stream(raw: &str) -> Vec<Tx> {
    let mut out: Vec<Tx> = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if !t.starts_with('{') {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<serde_json::Value>(t) else {
            continue;
        };
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("assistant") => {
                if let Some(content) = ev
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array())
                {
                    for c in content {
                        match c.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                if let Some(s) = c.get("text").and_then(|v| v.as_str()) {
                                    let clean = scrub_tool_names(squad::strip_ansi(s).trim());
                                    if !clean.trim().is_empty() {
                                        out.push(Tx::Reply(clean));
                                    }
                                }
                            }
                            Some("tool_use") => {
                                let label = c
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .map(|n| tool_action_label(n, c.get("input")))
                                    .unwrap_or_else(|| "tool".into());
                                if !matches!(out.last(), Some(Tx::Tool(s)) if *s == label) {
                                    out.push(Tx::Tool(label));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some("user") => {
                // The human's own words to the agent. Content is a string or an
                // array of blocks; only `text` blocks are the message (skip
                // `tool_result` blocks, which are tool output shown elsewhere).
                let content = ev.get("message").and_then(|m| m.get("content"));
                let text = match content {
                    Some(v) if v.is_string() => v.as_str().unwrap_or("").to_string(),
                    Some(v) if v.is_array() => v
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                        .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                        .collect::<Vec<_>>()
                        .join(" "),
                    _ => String::new(),
                };
                let clean = squad::strip_ansi(text.trim());
                if !clean.trim().is_empty() {
                    out.push(Tx::User(clean));
                }
            }
            Some("result") => {
                let err = ev
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                out.push(Tx::Result { ok: !err });
            }
            // Claude Code emits many verbose `system` frames per run; collapse
            // them to one status entry -- live progress is the spinner.
            Some("system") => {
                if !out.iter().any(|t| matches!(t, Tx::Status(_))) {
                    out.push(Tx::Status("agent started".into()));
                }
            }
            _ => {}
        }
    }
    out
}

/// Parse a stream-json log into an indented activity tree: a "what it did"
/// summary head (turns, tool-usage by server, files touched) followed by one
/// node per assistant turn, with that turn's thinking / replies / tool calls as
/// children and each `result` frame as a leaf. Tool names are masked to server
/// labels. Pure + unit-tested.
/// Build the group-chat board: every member's posts from the shared chat log,
/// newest last, each line colored by author (the human accented). This is the
/// always-available "group" — it needs no agent process, so it is live the
/// moment the dashboard opens.
/// Discover squad "groups" the user can switch between: the current repo plus
/// any sibling directory (same parent) that has its own `.conductor/swarm.json`.
/// The current group is always first.
fn discover_groups(current: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![current.to_path_buf()];
    if let Some(parent) = current.parent() {
        if let Ok(entries) = std::fs::read_dir(parent) {
            let mut sibs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p != current && p.join(".conductor").join("swarm.json").is_file())
                .collect();
            sibs.sort();
            out.extend(sibs);
        }
    }
    out
}

fn build_group_lines(repo: &Path) -> Vec<Line<'static>> {
    let msgs = chat::load_messages(repo);
    if msgs.is_empty() {
        return vec![Line::from(Span::styled(
            "no group messages yet — broadcast (b) or post to @all to start the thread",
            Style::default().fg(pal().muted),
        ))];
    }
    let mut lines: Vec<Line<'static>> = Vec::new();
    for m in msgs {
        let human = m.from == "human";
        let who = if human {
            "you".to_string()
        } else {
            format!("{} {}", avatar_face(&m.from), m.from)
        };
        let color = if human {
            pal().accent
        } else {
            avatar_color(&m.from)
        };
        let head = Style::default().fg(color).add_modifier(Modifier::BOLD);
        let to = if m.to == "all" {
            "→ group".to_string()
        } else {
            format!("→ @{}", m.to)
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{who} "), head),
            Span::styled(to, Style::default().fg(pal().faint)),
        ]));
        for l in squad::strip_ansi(m.text.trim()).lines() {
            lines.push(Line::from(Span::styled(
                format!("  {l}"),
                Style::default().fg(pal().ink),
            )));
        }
        lines.push(Line::from(""));
    }
    lines
}

fn build_tree(raw: &str) -> Vec<Line<'static>> {
    let mut body: Vec<Line<'static>> = Vec::new();
    let mut turn = 0usize;
    let mut tool_calls = 0usize;
    let mut servers: BTreeMap<String, usize> = BTreeMap::new();
    let mut files: BTreeSet<String> = BTreeSet::new();
    for line in raw.lines() {
        let t = line.trim();
        if !t.starts_with('{') {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<serde_json::Value>(t) else {
            continue;
        };
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("assistant") => {
                let Some(content) = ev
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array())
                else {
                    continue;
                };
                turn += 1;
                body.push(tree_line(0, "●", format!("turn {turn}"), pal().blue));
                for c in content {
                    match c.get("type").and_then(|v| v.as_str()) {
                        Some("thinking") => {
                            if let Some(s) = c.get("thinking").and_then(|v| v.as_str()) {
                                let snip = first_line(&squad::strip_ansi(s), 76);
                                if !snip.is_empty() {
                                    body.push(tree_line(1, "✎", snip, pal().faint));
                                }
                            }
                        }
                        Some("text") => {
                            if let Some(s) = c.get("text").and_then(|v| v.as_str()) {
                                let snip = first_line(&scrub_tool_names(&squad::strip_ansi(s)), 76);
                                if !snip.is_empty() {
                                    body.push(tree_line(1, "▪", snip, pal().ink));
                                }
                            }
                        }
                        Some("tool_use") => {
                            let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                            let server = tool_server_label(name);
                            tool_calls += 1;
                            *servers.entry(server.clone()).or_default() += 1;
                            // File-touching tools carry an input.file_path — collect basenames.
                            if matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
                                if let Some(fp) = c
                                    .get("input")
                                    .and_then(|i| i.get("file_path"))
                                    .and_then(|v| v.as_str())
                                {
                                    let base = fp.rsplit('/').next().unwrap_or(fp);
                                    files.insert(base.to_string());
                                }
                            }
                            body.push(tree_line(1, "→", format!("calling {server}"), pal().muted));
                        }
                        _ => {}
                    }
                }
            }
            Some("result") => {
                let err = ev
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let (glyph, txt, col) = if err {
                    ("✗", "error", pal().red)
                } else {
                    ("✓", "done", pal().green)
                };
                body.push(tree_line(0, glyph, txt.to_string(), col));
            }
            _ => {}
        }
    }

    // Prepend a "what it did" summary head (skipped when there's nothing yet).
    let mut out: Vec<Line<'static>> = Vec::new();
    if turn > 0 {
        out.push(tree_line(0, "▸", "summary".into(), pal().accent));
        out.push(tree_line(
            1,
            " ",
            format!("{turn} turns · {tool_calls} tool calls"),
            pal().muted,
        ));
        if !servers.is_empty() {
            let mut by_use: Vec<(String, usize)> = servers.into_iter().collect();
            by_use.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let s = by_use
                .iter()
                .map(|(k, v)| format!("{k} ×{v}"))
                .collect::<Vec<_>>()
                .join(" · ");
            out.push(tree_line(1, " ", format!("tools: {s}"), pal().muted));
        }
        if !files.is_empty() {
            let all: Vec<String> = files.into_iter().collect();
            let shown = all.iter().take(6).cloned().collect::<Vec<_>>().join(", ");
            let extra = if all.len() > 6 {
                format!(" +{}", all.len() - 6)
            } else {
                String::new()
            };
            out.push(tree_line(
                1,
                " ",
                format!("touched: {shown}{extra}"),
                pal().faint,
            ));
        }
        out.push(Line::from("")); // gap before the chronological tree
    }
    out.extend(body);
    out
}

/// One indented tree row: `depth` two-space steps, a colored glyph, then text.
fn tree_line(depth: usize, glyph: &str, text: String, color: Color) -> Line<'static> {
    Line::from(vec![
        Span::raw("  ".repeat(depth)),
        Span::styled(format!("{glyph} {text}"), Style::default().fg(color)),
    ])
}

/// First non-empty line of `s`, trimmed and capped to `max` chars.
fn first_line(s: &str, max: usize) -> String {
    let line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() <= max {
        line.to_string()
    } else {
        format!("{}…", line.chars().take(max).collect::<String>())
    }
}

/// Cheap per-agent rollup from a stream-json log: cumulative tokens + cost from
/// `result` frames, turn count, the set of files it edited (Edit/Write/MultiEdit
/// `input.file_path`), and a coarse current-activity label. Pure + unit-tested;
/// degrades gracefully when usage/cost fields are absent.
#[derive(Clone, Debug, Default, PartialEq)]
struct AgentStats {
    tokens: u64,
    cost_usd: f64,
    turns: u64,
    files: BTreeSet<String>,
    last_activity: String,
}

fn agent_stats(log: &str) -> AgentStats {
    let mut s = AgentStats::default();
    for line in log.lines() {
        let t = line.trim();
        if !t.starts_with('{') {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<serde_json::Value>(t) else {
            continue;
        };
        match ev.get("type").and_then(|v| v.as_str()) {
            Some("assistant") => {
                if let Some(content) = ev
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(|c| c.as_array())
                {
                    for c in content {
                        match c.get("type").and_then(|v| v.as_str()) {
                            Some("text") => {
                                if c.get("text")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|x| !x.trim().is_empty())
                                {
                                    s.last_activity = "thinking".into();
                                }
                            }
                            Some("tool_use") => {
                                let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                if matches!(name, "Edit" | "Write" | "MultiEdit" | "NotebookEdit")
                                    && let Some(fp) = c
                                        .get("input")
                                        .and_then(|i| i.get("file_path"))
                                        .and_then(|v| v.as_str())
                                    && !fp.is_empty()
                                {
                                    s.files.insert(fp.to_string());
                                }
                                if !name.is_empty() {
                                    s.last_activity =
                                        format!("calling {}", tool_server_label(name));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some("result") => {
                if let Some(cost) = ev.get("total_cost_usd").and_then(|v| v.as_f64()) {
                    s.cost_usd += cost;
                }
                if let Some(usage) = ev.get("usage") {
                    let inp = usage
                        .get("input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let out = usage
                        .get("output_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    s.tokens += inp + out;
                }
                if let Some(n) = ev.get("num_turns").and_then(|v| v.as_u64()) {
                    s.turns += n;
                }
                let err = ev
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                s.last_activity = if err { "error".into() } else { "done".into() };
            }
            _ => {}
        }
    }
    s
}

/// Compact token count: 950 -> "950", 12_400 -> "12.4k", 3_500_000 -> "3.5M".
fn fmt_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),                     // header
            Constraint::Min(3),                        // sidebar + main
            Constraint::Length(prompt_height(app, f)), // prompt (grows with the draft)
            Constraint::Length(1),                     // status/help
        ])
        .split(f.area());

    draw_header(f, root[0], app);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(28), Constraint::Min(20)])
        .split(root[1]);
    draw_sidebar(f, body[0], app);
    draw_main(f, body[1], app);

    draw_prompt(f, root[2], app);
    draw_status(f, root[3], app);

    if app.mode == Mode::Slash {
        draw_slash(f, f.area(), app);
    }
    if app.mode == Mode::MergeConfirm {
        draw_merge(f, f.area(), app);
    }
    if app.mode == Mode::ThemePicker {
        draw_theme_picker(f, f.area(), app);
    }
    if app.mode == Mode::GroupPicker {
        draw_group_picker(f, f.area(), app);
    }
}

/// The merge confirm/preview modal (or its result). Reuses the centered popup.
fn draw_merge(f: &mut Frame, area: Rect, app: &App) {
    let Some(mp) = app.merge.as_ref() else { return };
    let mut lines: Vec<Line> = Vec::new();

    if let Some(res) = &mp.result {
        for l in &res.lines {
            let color = if res.ok { pal().green } else { pal().red };
            lines.push(Line::from(Span::styled(
                l.clone(),
                Style::default().fg(color),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "  [any key] close",
            Style::default().fg(pal().muted),
        )));
    } else {
        // target selector
        let (base_style, cur_style) = match mp.target {
            MergeTarget::Base => (
                Style::default()
                    .fg(pal().accent)
                    .add_modifier(Modifier::BOLD),
                Style::default().fg(pal().faint),
            ),
            MergeTarget::Current => (
                Style::default().fg(pal().faint),
                Style::default()
                    .fg(pal().accent)
                    .add_modifier(Modifier::BOLD),
            ),
        };
        lines.push(Line::from(vec![
            Span::styled("into: ", Style::default().fg(pal().muted)),
            Span::styled(format!("{} ", truncate(&mp.base, 20)), base_style),
            Span::styled("↔ ", Style::default().fg(pal().faint)),
            Span::styled(truncate(&mp.current, 20), cur_style),
            Span::styled("   (←→)", Style::default().fg(pal().faint)),
        ]));
        // git line
        let git_line = match mp.textual_conflict {
            Some(k) => Line::from(Span::styled(
                format!(
                    "⛔ {} commit(s) · textual conflict in {k} file(s)",
                    mp.commits
                ),
                Style::default().fg(pal().red),
            )),
            None => Line::from(Span::styled(
                format!("✓ {} commit(s) · git-clean", mp.commits),
                Style::default().fg(pal().green),
            )),
        };
        lines.push(git_line);
        lines.push(Line::from(Span::styled(
            format!("⌥ {} memories fold in", mp.memories),
            Style::default().fg(pal().muted),
        )));
        lines.push(Line::from(Span::styled(
            if mp.retire_dirty {
                "worktree kept — uncommitted"
            } else {
                "∅ retires worktree + branch"
            }
            .to_string(),
            Style::default().fg(pal().faint),
        )));
        // semantic line
        let spin = SPINNER[app.spinner_frame % SPINNER.len()];
        let sem = match &mp.semantic {
            SemanticState::Running => Line::from(Span::styled(
                format!("{spin} semantic check…"),
                Style::default().fg(pal().blue),
            )),
            SemanticState::Clean => Line::from(Span::styled(
                "✓ no semantic conflicts",
                Style::default().fg(pal().green),
            )),
            SemanticState::Conflicts(k, reason) => Line::from(Span::styled(
                format!("⛔ {k} semantic conflict(s): {}", truncate(reason, 40)),
                Style::default().fg(pal().red),
            )),
            SemanticState::Unavailable(_) => Line::from(Span::styled(
                "⚠ semantic check unavailable",
                Style::default().fg(pal().amber),
            )),
        };
        lines.push(sem);
        lines.push(Line::from(""));
        // action hint
        let hint = if mp.textual_conflict.is_some() {
            "  git conflict — [n] cancel".to_string()
        } else if matches!(mp.semantic, SemanticState::Running) {
            "  [n] cancel   [v] re-check   (waiting on gate)".to_string()
        } else if matches!(mp.semantic, SemanticState::Conflicts(..)) && !mp.confirm_armed {
            "  [y] merge anyway?   [n] cancel   [v] re-check".to_string()
        } else if mp.confirm_armed {
            "  [y] confirm override   [n] cancel".to_string()
        } else {
            "  [y] merge   [n] cancel   [v] re-check".to_string()
        };
        lines.push(Line::from(Span::styled(
            hint,
            Style::default().fg(pal().muted),
        )));
    }

    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let popup = centered_rect(60, area, h);
    f.render_widget(Clear, popup);
    let title = format!(" merge @{} ", mp.agent.window);
    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(pal().accent))
                .title(title),
        ),
        popup,
    );
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let sup = match app.squad_mode {
        master::Mode::Manual => "manual",
        master::Mode::Master => "master",
    };
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let dir = app.repo.file_name().and_then(|n| n.to_str()).unwrap_or("~");
    let theme = base_name();
    let mut spans = vec![
        Span::styled(
            " GANGLIA SQUAD ",
            Style::default()
                .fg(Color::White)
                .bg(pal().red)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  {}  ", app.session),
            Style::default().fg(pal().muted),
        ),
        Span::styled(
            format!(
                "{} member{}  ",
                app.agents.len(),
                if app.agents.len() == 1 { "" } else { "s" }
            ),
            Style::default().fg(pal().blue).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("run: {}  ", app.run_mode),
            Style::default().fg(pal().ink),
        ),
        Span::styled(
            format!("supervise: {sup}"),
            Style::default().fg(pal().muted),
        ),
        Span::styled(format!("     {dir}"), Style::default().fg(pal().accent)),
        Span::styled(
            if app.branch.is_empty() {
                String::new()
            } else {
                format!("  @{}", app.branch)
            },
            Style::default().fg(pal().green),
        ),
        Span::styled(
            if user.is_empty() {
                String::new()
            } else {
                format!("  {user}")
            },
            Style::default().fg(pal().muted),
        ),
        Span::styled(format!("  theme:{theme}"), Style::default().fg(pal().faint)),
    ];
    // Unobtrusive "update available" note — only when the cached check says so.
    if let Some(latest) = &app.update {
        spans.push(Span::styled(
            format!("   ↑ v{latest} available · gng update"),
            Style::default()
                .fg(pal().amber)
                .add_modifier(Modifier::BOLD),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The bucket: every agent as one row — [n] glyph name … state.
fn draw_sidebar(f: &mut Frame, area: Rect, app: &App) {
    let items: Vec<ListItem> = app
        .agents
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let state = app.agent_state(a);
            let active = i == app.selected;
            let num = if i < 9 {
                format!("{} ", i + 1)
            } else {
                "  ".into()
            };
            let name_style = if active {
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(pal().ink)
            };
            // Roster search: highlight agents whose name matches the query.
            let hit = matches_query(&a.window, &app.search_query);
            let name_style = if hit {
                name_style.bg(Color::Rgb(48, 46, 34))
            } else {
                name_style
            };
            let marker = if hit {
                "⌕"
            } else if active {
                "▎"
            } else {
                " "
            };
            let s = app.stats.get(&a.window);
            // A merged agent reports where its work landed — its last log
            // activity is history now and would otherwise mask the badge.
            let act = match &a.merged_into {
                Some(t) => format!("merged → {t}"),
                None => s
                    .map(|x| x.last_activity.clone())
                    .filter(|x| !x.is_empty())
                    .unwrap_or_else(|| state.label().to_string()),
            };
            let (tk, cost) = s.map(|x| (x.tokens, x.cost_usd)).unwrap_or((0, 0.0));
            let meter = format!("   {} · {} tok · ${:.2}", act, fmt_tokens(tk), cost);
            let line1 = Line::from(vec![
                Span::styled(marker, Style::default().fg(pal().accent)),
                Span::styled(num, Style::default().fg(pal().faint)),
                Span::styled(
                    format!("{} ", state.glyph()),
                    Style::default().fg(state.color()),
                ),
                // per-agent avatar: stable-colored initial badge for scannability.
                // Colored themes get a filled badge; mono just a bold initial.
                Span::styled(
                    format!(" {} ", avatar_face(&a.window)),
                    if color_enabled() {
                        Style::default()
                            .fg(Color::Rgb(20, 20, 22))
                            .bg(avatar_color(&a.window))
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().add_modifier(Modifier::BOLD)
                    },
                ),
                Span::raw(" "),
                Span::styled(truncate(&a.window, 13), name_style),
            ]);
            let line2 = Line::from(Span::styled(
                truncate(&meter, 26),
                Style::default().fg(pal().faint),
            ));
            ListItem::new(vec![line1, line2])
        })
        .collect();
    let title = format!(" Agents ({}) ", app.agents.len());
    let widget = if items.is_empty() {
        List::new(vec![ListItem::new(Line::from(Span::styled(
            "  no agents — `gng squad add`",
            Style::default().fg(pal().muted),
        )))])
    } else {
        List::new(items)
    };
    f.render_widget(widget.block(block(title, true)), area);
}

/// The focused agent's transcript (or diff), full-width — the Claude Code face.
/// The focused agent's one-glance fleet line: who, what it's doing now, what it
/// has cost, and the files it has touched. Degrades to a hint when nothing has
/// happened yet or no agent is focused.
fn draw_agent_status(f: &mut Frame, area: Rect, app: &App) {
    let Some(w) = &app.detail_window else {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " no agent focused",
                Style::default().fg(pal().muted),
            ))),
            area,
        );
        return;
    };
    let st = app.stats.get(w).cloned().unwrap_or_default();
    let activity = if st.last_activity.is_empty() {
        "idle".to_string()
    } else {
        st.last_activity.clone()
    };
    let act_color = if activity.starts_with("calling") || activity == "thinking" {
        pal().blue
    } else if activity == "done" {
        pal().green
    } else if activity == "error" {
        pal().red
    } else {
        pal().muted
    };
    let line1 = Line::from(vec![
        Span::styled(
            format!(" @{w} "),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("· ", Style::default().fg(pal().faint)),
        Span::styled(activity, Style::default().fg(act_color)),
        Span::styled(
            format!(" · {} turns", st.turns),
            Style::default().fg(pal().muted),
        ),
        Span::styled(
            format!(" · {} tokens", fmt_tokens(st.tokens)),
            Style::default().fg(pal().muted),
        ),
        Span::styled(
            format!(" · ${:.2}", st.cost_usd),
            Style::default().fg(pal().green),
        ),
        Span::styled(
            format!(" · {} files", st.files.len()),
            Style::default().fg(pal().muted),
        ),
    ]);
    let files_line = if st.files.is_empty() {
        Line::from(Span::styled(
            " files touched: none yet",
            Style::default().fg(pal().faint),
        ))
    } else {
        let names: Vec<String> = st
            .files
            .iter()
            .map(|p| p.rsplit(['/', '\\']).next().unwrap_or(p).to_string())
            .collect();
        let joined = names.join(" · ");
        let cap = (area.width as usize).saturating_sub(9);
        Line::from(vec![
            Span::styled(" files: ", Style::default().fg(pal().faint)),
            Span::styled(truncate(&joined, cap), Style::default().fg(pal().muted)),
        ])
    };
    f.render_widget(Paragraph::new(vec![line1, files_line]), area);
}

/// Render a markdown agent reply into owned lines, giving fenced code blocks a
/// distinct dark slab (with a faint language tag) so code reads clearly apart
/// from prose. Prose runs go through `tui_markdown`; code runs render raw (the
/// terminal is already monospace) on the code surface.
fn render_reply(text: &str) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut prose = String::new();
    let mut in_code = false;

    fn flush_prose(prose: &mut String, out: &mut Vec<Line<'static>>) {
        if prose.is_empty() {
            return;
        }
        for l in tui_markdown::from_str(prose).lines {
            out.push(own_line(l));
        }
        prose.clear();
    }

    for raw in text.lines() {
        let trimmed = raw.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if in_code {
                in_code = false; // closing fence
            } else {
                flush_prose(&mut prose, &mut out); // opening fence
                in_code = true;
                let lang = rest.trim();
                let tag = if lang.is_empty() {
                    " code".to_string()
                } else {
                    format!(" {lang}")
                };
                out.push(
                    Line::from(Span::styled(
                        tag,
                        Style::default().fg(pal().faint).bg(pal().code_bg),
                    ))
                    .style(Style::default().bg(pal().code_bg)),
                );
            }
            continue;
        }
        if in_code {
            out.push(
                Line::from(Span::styled(
                    format!("  {raw}"),
                    Style::default().fg(pal().code_fg).bg(pal().code_bg),
                ))
                .style(Style::default().bg(pal().code_bg)),
            );
        } else {
            prose.push_str(raw);
            prose.push('\n');
        }
    }
    flush_prose(&mut prose, &mut out); // trailing prose after the last fence
    out
}

/// Clone a borrowed markdown line into an owned (`'static`) one, preserving
/// per-span styles and the line's own style/alignment.
fn own_line(l: Line) -> Line<'static> {
    let spans: Vec<Span<'static>> = l
        .spans
        .into_iter()
        .map(|s| Span::styled(s.content.into_owned(), s.style))
        .collect();
    let mut nl = Line::from(spans);
    nl.style = l.style;
    nl.alignment = l.alignment;
    nl
}

fn draw_main(f: &mut Frame, area: Rect, app: &mut App) {
    let split = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(3)])
        .split(area);
    let status_area = split[0];
    let body_area = split[1];
    draw_agent_status(f, status_area, app);
    let inner_h = body_area.height.saturating_sub(2) as usize;
    // Build the full line set; scroll windowing is applied uniformly below.
    let (kind, mut all_lines): (&str, Vec<Line>) = match app.detail {
        Detail::Log => {
            let mut lines: Vec<Line> = Vec::new();
            let n_tx = app.log_lines.len();
            for (idx, tx) in app.log_lines.iter().enumerate() {
                match tx {
                    Tx::User(text) => {
                        if !lines.is_empty() {
                            lines.push(Line::from(""));
                        }
                        lines.push(Line::from(Span::styled(
                            format!("you \u{25b8} {text}"),
                            Style::default()
                                .fg(pal().accent)
                                .add_modifier(Modifier::BOLD),
                        )));
                    }
                    Tx::Reply(text) => {
                        if !lines.is_empty() {
                            lines.push(Line::from(""));
                        }
                        for l in render_reply(text) {
                            lines.push(l);
                        }
                        lines.push(Line::from(""));
                    }
                    Tx::Status(msg) => lines.push(Line::from(Span::styled(
                        format!("• {msg}"),
                        Style::default().fg(pal().muted),
                    ))),
                    // tool call: show which MCP/server is in flight (spinner) or was used
                    Tx::Tool(server) => {
                        let active = app.status.starts_with("running") && idx + 1 == n_tx;
                        if active {
                            let spin = SPINNER[app.spinner_frame % SPINNER.len()];
                            lines.push(Line::from(Span::styled(
                                format!("{spin} calling {server}…"),
                                Style::default().fg(pal().blue),
                            )));
                        } else {
                            lines.push(Line::from(Span::styled(
                                format!("· {server}"),
                                Style::default().fg(pal().muted),
                            )));
                        }
                    }
                    Tx::Result { ok } => {
                        let (text, color) = if *ok {
                            ("✓ done", pal().green)
                        } else {
                            ("✗ error", pal().red)
                        };
                        lines.push(Line::from(Span::styled(text, Style::default().fg(color))));
                    }
                }
            }
            // one live spinner line while the focused agent is running
            if app.status.starts_with("running")
                && !matches!(app.log_lines.last(), Some(Tx::Tool(_)))
            {
                let f = SPINNER[app.spinner_frame % SPINNER.len()];
                lines.push(Line::from(Span::styled(
                    format!("{f} thinking…"),
                    Style::default().fg(pal().muted),
                )));
            }
            ("transcript", collapse_blank_runs(lines))
        }
        Detail::Diff => {
            let lines = app
                .diff_text
                .lines()
                .map(|l| {
                    let style = if l.starts_with('+') && !l.starts_with("+++") {
                        Style::default().fg(pal().green)
                    } else if l.starts_with('-') && !l.starts_with("---") {
                        Style::default().fg(pal().red)
                    } else if l.starts_with("@@") {
                        Style::default().fg(pal().blue)
                    } else {
                        Style::default().fg(pal().muted)
                    };
                    Line::from(Span::styled(l.to_string(), style))
                })
                .collect();
            ("diff", lines)
        }
        Detail::Tree => ("tree", app.tree_lines.clone()),
        Detail::Group => ("group", app.group_lines.clone()),
    };
    // Measure the transcript in wrapped *rows* (not logical lines) so tail-follow
    // and scrolling account for lines that wrap — otherwise the newest output can
    // sit below the viewport when lines are long. Width is the block's inner text
    // width (borders take one column each side).
    let avail_w = (body_area.width as usize).saturating_sub(2);
    let total_rows = measure_rows(&all_lines, avail_w);
    // Find-in-transcript: locate matches on the freshly built lines (so it tracks
    // streaming), jump the current match into view, then highlight matched lines.
    let mut search_tag = String::new();
    let query = app.search_query.clone();
    if query.is_empty() {
        app.search_count = 0;
    } else {
        let matches: Vec<usize> = all_lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matches_query(&line_text(l), &query))
            .map(|(i, _)| i)
            .collect();
        app.search_count = matches.len();
        if app.search_idx >= matches.len() {
            app.search_idx = matches.len().saturating_sub(1);
        }
        if let Some(&mline) = matches.get(app.search_idx) {
            if app.search_jump {
                // Bring the match into view in wrapped-row space.
                let row_end = measure_rows(&all_lines[..=mline], avail_w);
                app.scroll = scroll_target(total_rows, inner_h, row_end);
                app.search_jump = false;
            }
            for &i in &matches {
                let bg = if i == mline {
                    Color::Rgb(74, 68, 40) // current match — brighter
                } else {
                    Color::Rgb(48, 46, 34) // other matches — subtle
                };
                all_lines[i].style = all_lines[i].style.bg(bg);
            }
        }
        search_tag = format!(
            " ⌕{}/{}",
            if app.search_count == 0 {
                0
            } else {
                app.search_idx + 1
            },
            app.search_count
        );
    }
    // Scroll in wrapped rows: `scroll` counts rows above the live tail (0 = follow
    // bottom). Rendering the full line set and scrolling by rows keeps the newest
    // output pinned to the bottom even when lines wrap.
    let (row_offset, scroll) = scroll_offset(total_rows, inner_h, app.scroll);
    let scroll_tag = if scroll > 0 {
        format!(" ↑{scroll}")
    } else {
        String::new()
    };
    let title = match &app.detail_window {
        Some(w) => format!(
            " {} {} · {} · {}{}{} ",
            status_glyph(&app.status),
            w,
            branch_of(app, w),
            kind,
            scroll_tag,
            search_tag
        ),
        None => format!(" {kind}{scroll_tag}{search_tag} "),
    };
    let body = if app.agents.is_empty() {
        // No squad yet — a clear, unmissable call-to-action (not a blank pane).
        vec![
            Line::from(""),
            Line::from(Span::styled(
                "No agents in this squad yet.",
                Style::default().fg(pal().ink).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Start a whole squad:",
                Style::default().fg(pal().muted),
            )),
            Line::from(Span::styled(
                "  gng squad new \"<feature>\"",
                Style::default().fg(pal().accent),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "…or add one agent right here:",
                Style::default().fg(pal().muted),
            )),
            Line::from(Span::styled(
                "  press  a  to add an agent   ·   /  for all commands",
                Style::default().fg(pal().accent),
            )),
        ]
    } else if all_lines.is_empty() {
        vec![Line::from(Span::styled(
            "  nothing yet — press Enter to send this agent a prompt, or r to run it",
            Style::default().fg(pal().muted),
        ))]
    } else {
        all_lines
    };
    f.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: false })
            .block(block(title, true))
            .scroll((row_offset, 0))
            .alignment(if app.agents.is_empty() {
                Alignment::Center
            } else {
                Alignment::Left
            }),
        body_area,
    );
    // Persist the clamped scroll so key handling stays in a valid range.
    app.scroll = scroll;
}

fn branch_of(app: &App, window: &str) -> String {
    app.agents
        .iter()
        .find(|a| a.window == window)
        .map(|a| truncate(&a.branch, 24))
        .unwrap_or_default()
}

fn status_glyph(status: &str) -> &'static str {
    if status.starts_with("running") {
        "●"
    } else if status.starts_with("done") {
        "✓"
    } else if status.starts_with("failed") {
        "✕"
    } else {
        "○"
    }
}

/// How tall the compose box needs to be: 2 rows of border plus however many
/// rows the draft wraps to, capped so it can never crowd out the transcript.
/// A one-line box silently hid anything longer than the terminal width, which
/// made a pasted prompt look like it had not arrived.
fn prompt_height(app: &App, f: &Frame) -> u16 {
    let composing = matches!(
        app.mode,
        Mode::Insert | Mode::Broadcast | Mode::AddMember | Mode::ConfirmInit
    );
    let draft = if composing { app.input.as_str() } else { "" };
    prompt_rows(draft, f.area().width, f.area().height)
}

/// Rows the compose block needs for `draft` in a `w`×`h` terminal, borders
/// included. Pure so the wrapping maths is testable.
fn prompt_rows(draft: &str, w: u16, h: u16) -> u16 {
    if draft.is_empty() {
        return 3;
    }
    // Label width is padded generously; being a column off only costs a row.
    let inner = w.saturating_sub(2 + 14).max(20) as usize;
    let rows: usize = draft
        .split('\n')
        .map(|l| l.chars().count().div_ceil(inner).max(1))
        .sum();
    let max_rows = (h / 3).clamp(1, 8) as usize;
    2 + rows.clamp(1, max_rows) as u16
}

/// The compose box at the bottom, always addressed to the focused agent (or
/// every agent, in broadcast mode). Wraps, so a long or multi-line draft is
/// visible while it is being typed.
fn draw_prompt(f: &mut Frame, area: Rect, app: &App) {
    let focus = app.selected_window().unwrap_or("—").to_string();
    let (label, label_color, content, style) = match app.mode {
        Mode::Insert => (
            format!("{focus} ▸ "),
            pal().accent,
            app.input.clone(),
            Style::default().fg(Color::White),
        ),
        Mode::Broadcast => (
            "broadcast ▸ ".to_string(),
            pal().amber,
            app.input.clone(),
            Style::default().fg(Color::White),
        ),
        Mode::AddMember => {
            let (c, s) = if app.input.is_empty() {
                (
                    "new agent task — empty lets master pick one".to_string(),
                    Style::default().fg(pal().muted),
                )
            } else {
                (app.input.clone(), Style::default().fg(Color::White))
            };
            ("+ agent ▸ ".to_string(), pal().green, c, s)
        }
        Mode::ConfirmInit => {
            let (c, s) = if app.input.is_empty() {
                (
                    "name the repo, then Enter to create it (Esc cancels)".to_string(),
                    Style::default().fg(pal().muted),
                )
            } else {
                (app.input.clone(), Style::default().fg(Color::White))
            };
            ("no git repo · create ▸ ".to_string(), pal().amber, c, s)
        }
        Mode::Search => {
            let hint = format!(
                "{}   ({}/{} · n/N next/prev · Esc close)",
                app.search_query,
                if app.search_count == 0 {
                    0
                } else {
                    app.search_idx + 1
                },
                app.search_count
            );
            (
                "search ▸ ".to_string(),
                pal().blue,
                hint,
                Style::default().fg(Color::White),
            )
        }
        _ => {
            if let Some(t) = &app.toast {
                (
                    format!("{focus} ▸ "),
                    pal().accent,
                    t.clone(),
                    Style::default().fg(pal().muted),
                )
            } else {
                (
                    format!("{focus} ▸ "),
                    pal().accent,
                    "Enter to reply · b broadcast · d log/diff · g tree · / commands".to_string(),
                    Style::default().fg(pal().faint),
                )
            }
        }
    };
    let typing = matches!(app.mode, Mode::Insert | Mode::Broadcast)
        || (matches!(app.mode, Mode::AddMember | Mode::ConfirmInit) && !app.input.is_empty());
    let active = typing || app.mode == Mode::Search;
    let cursor = if typing { "▏" } else { "" };
    // A pasted draft can carry its own newlines; give each one its own row so
    // the block shows the message as it will be sent.
    let head = Style::default()
        .fg(label_color)
        .add_modifier(Modifier::BOLD);
    let mut rows: Vec<Line> = Vec::new();
    let mut parts = content.split('\n').peekable();
    let first = parts.next().unwrap_or_default().to_string();
    let tail_empty = parts.peek().is_none();
    rows.push(Line::from(vec![
        Span::styled(label, head),
        Span::styled(
            if tail_empty {
                format!("{first}{cursor}")
            } else {
                first
            },
            style,
        ),
    ]));
    let rest: Vec<&str> = parts.collect();
    for (i, l) in rest.iter().enumerate() {
        let last = i + 1 == rest.len();
        rows.push(Line::from(Span::styled(
            if last {
                format!("{l}{cursor}")
            } else {
                l.to_string()
            },
            style,
        )));
    }
    f.render_widget(
        Paragraph::new(rows).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(if active { pal().accent } else { pal().muted })),
        ),
        area,
    );
}

fn draw_status(f: &mut Frame, area: Rect, app: &App) {
    let needs = app.needs_you_count();
    let mut spans = vec![Span::styled(
        " ⇥ next · 1-9 jump · ↑↓ scroll · ^F find · d log/diff · g tree · G group · P switch · b broadcast · a add · r run · s stop · m merge · / cmds · q quit ",
        Style::default().fg(pal().muted),
    )];
    if needs > 0 {
        spans.push(Span::styled(
            format!(" ◆ {needs} needs you "),
            Style::default()
                .fg(pal().amber)
                .add_modifier(Modifier::BOLD),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The `/` command palette overlay (centered popup with live filtering).
fn draw_slash(f: &mut Frame, area: Rect, app: &App) {
    let matches = app.slash_matches();
    let h = (matches.len() as u16 + 3).min(area.height.saturating_sub(2));
    let popup = centered_rect(60, area, h);
    f.render_widget(Clear, popup);
    let mut items: Vec<ListItem> = Vec::new();
    for (i, (name, desc)) in matches.iter().enumerate() {
        let sel = i == app.slash_sel;
        let name_style = if sel {
            Style::default()
                .fg(Color::White)
                .bg(pal().red)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(pal().red)
        };
        items.push(ListItem::new(Line::from(vec![
            Span::styled(format!(" /{name} "), name_style),
            Span::styled(format!("  {desc}"), Style::default().fg(pal().muted)),
        ])));
    }
    if items.is_empty() {
        items.push(ListItem::new(Line::from(Span::styled(
            "  no match",
            Style::default().fg(pal().muted),
        ))));
    }
    let title = format!(" /{}_ ", app.slash_filter);
    f.render_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(pal().red))
                .title(title),
        ),
        popup,
    );
}

fn draw_theme_picker(f: &mut Frame, area: Rect, app: &App) {
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        "up/down preview · Enter apply · Esc cancel",
        Style::default().fg(pal().muted),
    ));
    lines.push(Line::from(""));
    for (i, name) in THEME_NAMES.iter().enumerate() {
        let sel = i == app.theme_sel;
        let marker = if sel { "> " } else { "  " };
        let tag = if *name == app.theme_saved_base {
            "  (current)"
        } else {
            ""
        };
        let style = if sel {
            Style::default().fg(pal().accent)
        } else {
            Style::default().fg(pal().ink)
        };
        lines.push(Line::styled(format!("{marker}{name}{tag}"), style));
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "custom colors: edit ~/.gng/theme.toml",
        Style::default().fg(pal().faint),
    ));
    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let popup = centered_rect(40, area, h);
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(pal().accent))
                .title(" theme "),
        ),
        popup,
    );
}

fn draw_group_picker(f: &mut Frame, area: Rect, app: &App) {
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::styled(
        "up/down select · Enter switch · Esc cancel",
        Style::default().fg(pal().muted),
    ));
    lines.push(Line::from(""));
    if app.groups.is_empty() {
        lines.push(Line::styled(
            "no other squad groups found beside this one",
            Style::default().fg(pal().faint),
        ));
    }
    for (i, p) in app.groups.iter().enumerate() {
        let sel = i == app.group_sel;
        let marker = if sel { "> " } else { "  " };
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let tag = if *p == app.repo { "  (current)" } else { "" };
        let style = if sel {
            Style::default().fg(pal().accent)
        } else {
            Style::default().fg(pal().ink)
        };
        lines.push(Line::styled(format!("{marker}{name}{tag}"), style));
    }
    let h = (lines.len() as u16 + 2).min(area.height.saturating_sub(2));
    let popup = centered_rect(40, area, h);
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(pal().accent))
                .title(" groups "),
        ),
        popup,
    );
}

fn centered_rect(percent_x: u16, area: Rect, height: u16) -> Rect {
    let w = area.width * percent_x / 100;
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect {
        x,
        y,
        width: w,
        height,
    }
}

fn block(title: String, active: bool) -> Block<'static> {
    let style = if active {
        Style::default().fg(pal().red)
    } else {
        Style::default().fg(pal().muted)
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(style)
        .title(title)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn newly_added_windows_none_snapshot_launches_nothing() {
        // A stray/duplicate ADD_OK with no add in flight must never diff against
        // an empty set (which would treat every roster member as "new").
        let current = w(&["alpha", "beta"]);
        assert!(newly_added_windows(None, &current).is_empty());
    }

    #[test]
    fn newly_added_windows_empty_snapshot_is_first_member() {
        // Add into a previously empty squad: the one new member is launched.
        let current = w(&["only-one"]);
        assert_eq!(newly_added_windows(Some(&[]), &current), w(&["only-one"]));
    }

    #[test]
    fn newly_added_windows_returns_only_the_diff() {
        let pre = w(&["alpha", "beta"]);
        let current = w(&["alpha", "beta", "gamma"]);
        assert_eq!(newly_added_windows(Some(&pre), &current), w(&["gamma"]));
    }

    #[test]
    fn newly_added_windows_no_change_launches_nothing() {
        // Add rejected (duplicate window) → roster unchanged → nothing to launch.
        let pre = w(&["alpha", "beta"]);
        let current = w(&["alpha", "beta"]);
        assert!(newly_added_windows(Some(&pre), &current).is_empty());
    }

    #[test]
    fn newly_added_windows_catches_multiple_new_members() {
        let pre = w(&["alpha"]);
        let current = w(&["alpha", "beta", "gamma"]);
        assert_eq!(
            newly_added_windows(Some(&pre), &current),
            w(&["beta", "gamma"])
        );
    }

    #[test]
    fn parse_stream_collapses_system_spam_and_types_events() {
        // 9 consecutive `system` frames (the real bug) + one reply + a result.
        let mut lines: Vec<String> = (0..9)
            .map(|i| format!(r#"{{"type":"system","subtype":"s{i}"}}"#))
            .collect();
        lines.push(
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi **there**"}]}}"#
                .into(),
        );
        lines.push(r#"{"type":"result","is_error":false}"#.into());
        let tx = parse_stream(&lines.join("\n"));

        let statuses = tx.iter().filter(|t| matches!(t, Tx::Status(_))).count();
        assert_eq!(statuses, 1, "9 system frames collapse to one: {tx:?}");
        assert!(
            tx.iter()
                .any(|t| matches!(t, Tx::Reply(r) if r.contains("there"))),
            "assistant text -> Reply: {tx:?}"
        );
        assert!(
            tx.contains(&Tx::Result { ok: true }),
            "result -> Result: {tx:?}"
        );
    }

    #[test]
    fn scrub_tool_names_masks_any_mcp_server() {
        let out = scrub_tool_names("use mcp__playwright__browser_click and code_grep to check");
        assert!(!out.contains("mcp__"), "mcp tool name leaked: {out}");
        assert!(
            !out.contains("code_grep"),
            "friendly tool name leaked: {out}"
        );
        assert!(
            out.contains("use") && out.contains("check"),
            "surrounding prose should survive: {out}"
        );
    }

    #[test]
    fn discover_groups_finds_current_and_siblings() {
        let base = std::env::temp_dir().join(format!("grpdisc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mk = |name: &str, squad: bool| {
            let d = base.join(name);
            std::fs::create_dir_all(d.join(".conductor")).unwrap();
            if squad {
                std::fs::write(d.join(".conductor").join("swarm.json"), "{}").unwrap();
            }
            d
        };
        let cur = mk("cur", true);
        let sib = mk("sib", true);
        let _plain = mk("plain", false); // no swarm.json -> excluded
        let groups = discover_groups(&cur);
        assert_eq!(groups[0], cur, "current group is first");
        assert!(groups.contains(&sib), "sibling squad discovered");
        assert!(
            !groups.iter().any(|p| p.ends_with("plain")),
            "non-squad dir excluded: {groups:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn prompt_grows_with_the_draft_and_stays_bounded() {
        // Empty compose line: border + one row.
        assert_eq!(prompt_rows("", 100, 40), 3);
        // A draft that fits on one row doesn't grow the box.
        assert_eq!(prompt_rows("ship it", 100, 40), 3);
        // A pasted paragraph wider than the terminal wraps instead of hiding.
        let long = "x".repeat(300);
        assert!(
            prompt_rows(&long, 100, 40) > 3,
            "long draft must wrap onto extra rows"
        );
        // Explicit newlines each take a row.
        assert_eq!(prompt_rows("a\nb\nc", 100, 40), 5);
        // Never taller than a third of the screen, and never past the cap.
        assert!(prompt_rows(&"y\n".repeat(50), 100, 12) <= 6);
        assert!(prompt_rows(&"y\n".repeat(50), 100, 200) <= 10);
    }

    #[test]
    fn parse_stream_echoes_user_message_and_memory_label() {
        let raw = [
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"fix the login bug"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"noise"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__ganglia__code_memory","input":{"action":"recall"}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__ganglia__code_memory","input":{"action":"save"}}]}}"#,
        ]
        .join("\n");
        let tx = parse_stream(&raw);
        assert!(
            tx.contains(&Tx::User("fix the login bug".into())),
            "human message echoed: {tx:?}"
        );
        assert!(
            !tx.iter()
                .any(|t| matches!(t, Tx::User(s) if s.contains("noise"))),
            "tool_result must not show as a user message: {tx:?}"
        );
        assert!(
            tx.contains(&Tx::Tool("recalling memory".into()))
                && tx.contains(&Tx::Tool("remembering".into())),
            "memory action reads as recalling/remembering: {tx:?}"
        );
    }

    #[test]
    fn parse_stream_tool_use_shows_server_not_tool() {
        let raw = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__playwright__browser_click"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__ganglia__code_grep"}]}}"#,
        ]
        .join("\n");
        let tx = parse_stream(&raw);
        assert!(
            tx.contains(&Tx::Tool("playwright".into())),
            "mcp server label, not the tool: {tx:?}"
        );
        assert!(
            tx.contains(&Tx::Tool("searching the code graph".into())),
            "ganglia code tool reads as a friendly action: {tx:?}"
        );
        assert!(
            !tx.iter().any(|t| matches!(t, Tx::Tool(s)
                if s.contains("browser_click") || s.contains("code_grep"))),
            "specific tool name must never leak: {tx:?}"
        );
    }

    #[test]
    fn parse_stream_dedupes_same_server_and_maps_builtins() {
        let raw = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__ganglia__code_grep"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"mcp__ganglia__code_grep"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read"}]}}"#,
        ]
        .join("\n");
        let tx = parse_stream(&raw);
        let tools: Vec<&String> = tx
            .iter()
            .filter_map(|t| match t {
                Tx::Tool(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            vec!["searching the code graph", "shell", "files"],
            "consecutive same-label calls dedupe; builtins bucket: {tx:?}"
        );
    }

    #[test]
    fn agent_stats_extracts_tokens_cost_and_files() {
        let raw = [
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"working on it"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"src/conductor/squad_tui.rs"}}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"src/main.rs"}}]}}"#,
            r#"{"type":"result","is_error":false,"total_cost_usd":0.0821,"num_turns":8,"usage":{"input_tokens":12000,"output_tokens":400}}"#,
        ]
        .join("\n");
        let s = agent_stats(&raw);
        assert_eq!(s.tokens, 12400, "input+output tokens summed: {s:?}");
        assert!(
            (s.cost_usd - 0.0821).abs() < 1e-9,
            "cost from result: {s:?}"
        );
        assert_eq!(s.turns, 8, "num_turns captured: {s:?}");
        assert_eq!(s.files.len(), 2, "two distinct edited files: {s:?}");
        assert!(
            s.files.contains("src/main.rs"),
            "Write file_path captured: {s:?}"
        );
        assert_eq!(
            s.last_activity, "done",
            "activity resolves to done after an ok result: {s:?}"
        );
    }

    #[test]
    fn agent_stats_degrades_without_usage_fields() {
        // A result frame missing usage/cost/turns must not panic or corrupt totals.
        let s = agent_stats(r#"{"type":"result","is_error":true}"#);
        assert_eq!(s.tokens, 0);
        assert_eq!(s.cost_usd, 0.0);
        assert_eq!(s.turns, 0);
        assert_eq!(s.last_activity, "error");
    }

    #[test]
    fn render_reply_gives_code_blocks_a_distinct_slab() {
        let lines = render_reply("intro text\n```rust\nlet x = 1;\n```\noutro");
        // Fence markers themselves never reach the transcript.
        assert!(
            lines.iter().all(|l| !line_plain(l).contains("```")),
            "raw code fence leaked into output"
        );
        // The code line is present and painted on the code surface.
        let code = lines
            .iter()
            .find(|l| line_plain(l).contains("let x = 1;"))
            .expect("code line missing");
        assert_eq!(
            code.style.bg,
            Some(pal().code_bg),
            "code line not on the code slab: {code:?}"
        );
        // Prose is still rendered (and not on the code slab).
        assert!(
            lines
                .iter()
                .any(|l| line_plain(l).contains("intro text") && l.style.bg != Some(pal().code_bg)),
            "prose line missing or mis-styled"
        );
    }

    fn line_plain(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn git_preview_helpers_on_a_temp_repo() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let git = |args: &[&str]| {
            Command::new("git")
                .arg("-C")
                .arg(p)
                .args(args)
                .output()
                .unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(p.join("f.txt"), "base\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);

        // clean side branch: adds a *different* file → 1 commit ahead, no conflict
        git(&["checkout", "-qb", "feat"]);
        std::fs::write(p.join("g.txt"), "new\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "feat"]);
        assert_eq!(git_commit_count(p, "main", "feat"), 1);
        assert_eq!(git_textual_conflict(p, "main", "feat"), None);

        // diverge main on the same file → textual conflict vs feat's sibling
        git(&["checkout", "-q", "main"]);
        std::fs::write(p.join("f.txt"), "main-change\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "mainchg"]);
        git(&["checkout", "-qb", "other", "feat"]);
        std::fs::write(p.join("f.txt"), "feat-change\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "featchg"]);
        assert!(
            git_textual_conflict(p, "main", "other").is_some(),
            "expected a textual conflict on f.txt"
        );

        // dirty detection
        assert!(!worktree_is_dirty(p.to_str().unwrap()));
        std::fs::write(p.join("f.txt"), "uncommitted\n").unwrap();
        assert!(worktree_is_dirty(p.to_str().unwrap()));
    }

    #[test]
    fn repro_resolve_theme_reads_theme_toml() {
        if !crate::local_memory::in_own_process() {
            return;
        }
        // Point HOME at a temp dir with a theme.toml that overrides accent.
        let dir = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("HOME");
        let prev_gng = std::env::var_os("GNG_THEME");
        unsafe {
            std::env::set_var("HOME", dir.path());
            std::env::remove_var("GNG_THEME");
        }
        let gngdir = dir.path().join(".gng");
        std::fs::create_dir_all(&gngdir).unwrap();
        std::fs::write(
            gngdir.join("theme.toml"),
            "base = \"dark\"\naccent = \"#ff8800\"\n",
        )
        .unwrap();

        let p = resolve_theme();
        assert_eq!(
            p.accent,
            Color::Rgb(0xff, 0x88, 0x00),
            "resolve_theme did NOT apply theme.toml accent"
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            if let Some(v) = prev_gng {
                std::env::set_var("GNG_THEME", v);
            }
        }
    }

    #[test]
    fn parse_hex_accepts_valid_rejects_garbage() {
        assert_eq!(parse_hex("#e6e2da"), Some(Color::Rgb(0xe6, 0xe2, 0xda)));
        assert_eq!(parse_hex("e6e2da"), Some(Color::Rgb(0xe6, 0xe2, 0xda)));
        assert_eq!(parse_hex("  #FF8800 "), Some(Color::Rgb(0xff, 0x88, 0x00)));
        assert_eq!(parse_hex("#fff"), None); // too short
        assert_eq!(parse_hex("#gggggg"), None); // non-hex
        assert_eq!(parse_hex(""), None);
    }

    #[test]
    fn apply_theme_file_overrides_only_named_tokens() {
        let mut p = Palette::dark();
        let base_ink = p.ink;
        let tf = ThemeFile {
            accent: Some("#ff8800".into()),
            red: Some("not-a-color".into()), // ignored → keeps base
            ..Default::default()
        };
        let applied = apply_theme_file(&mut p, &tf);
        assert_eq!(p.accent, Color::Rgb(0xff, 0x88, 0x00), "accent overridden");
        assert_eq!(p.red, Palette::dark().red, "bad hex keeps base value");
        assert_eq!(p.ink, base_ink, "untouched token unchanged");
        assert_eq!(applied, 1, "only the valid accent counts (bad red skipped)");
    }

    #[test]
    fn apply_theme_file_avatars_fill_all_eight_slots() {
        let mut p = Palette::dark();
        let tf = ThemeFile {
            avatars: Some(vec!["#111111".into(), "#222222".into()]),
            ..Default::default()
        };
        apply_theme_file(&mut p, &tf);
        // Two colors cycle across all 8 slots.
        assert_eq!(p.avatars[0], Color::Rgb(0x11, 0x11, 0x11));
        assert_eq!(p.avatars[1], Color::Rgb(0x22, 0x22, 0x22));
        assert_eq!(p.avatars[2], Color::Rgb(0x11, 0x11, 0x11));
        assert_eq!(p.avatars[7], Color::Rgb(0x22, 0x22, 0x22));
    }

    #[test]
    fn starter_theme_toml_round_trips_to_dark() {
        // The scaffold must parse and reproduce the dark preset (a no-op theme).
        let tf: ThemeFile = toml::from_str(&starter_theme_toml()).expect("starter parses");
        let mut p = Palette::dark();
        apply_theme_file(&mut p, &tf);
        let d = Palette::dark();
        assert_eq!(p.ink, d.ink);
        assert_eq!(p.accent, d.accent);
        assert_eq!(p.avatars, d.avatars);
        assert_eq!(tf.base.as_deref(), Some("dark"));
    }

    #[test]
    fn palette_presets_are_distinct_and_mono_is_colorless() {
        // Mono paints everything the terminal default (Reset) — the NO_COLOR path.
        let m = Palette::mono();
        assert_eq!(m.ink, Color::Reset);
        assert_eq!(m.red, Color::Reset);
        assert!(m.avatars.iter().all(|c| *c == Color::Reset));
        // Light vs dark actually differ (not the same struct by accident).
        assert_ne!(Palette::dark().ink, Palette::light().ink);
        assert_ne!(Palette::dark().code_bg, Palette::light().code_bg);
    }

    #[test]
    fn avatar_is_stable_and_readable() {
        // Same name → same color every refresh (stable, scannable).
        assert_eq!(avatar_color("alpha"), avatar_color("alpha"));
        // avatar_face is stable per name and varies across names.
        assert_eq!(avatar_face("alpha"), avatar_face("alpha"));
        assert_ne!(avatar_face("alpha"), avatar_face("zulu-delta-9"));
        // Initial is the first alphanumeric, uppercased; non-alnum falls back.
        assert_eq!(avatar_initial("alpha"), 'A');
        assert_eq!(avatar_initial("  bravo"), 'B');
        assert_eq!(avatar_initial("3-fix"), '3');
        assert_eq!(avatar_initial("…"), '?');
    }

    #[test]
    fn build_tree_nests_turns_thinking_tools_and_results() {
        let log = [
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"first I plan\nthen act"},{"type":"text","text":"Fixing the bug"},{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"result","is_error":false}"#,
        ]
        .join("\n");
        let tree = build_tree(&log);
        let plain: Vec<String> = tree.iter().map(line_plain).collect();
        // turn header at depth 0, then indented children, then a done leaf.
        assert!(plain.iter().any(|l| l.contains("turn 1")));
        assert!(
            plain
                .iter()
                .any(|l| l.starts_with("  ✎ ") && l.contains("first I plan")),
            "thinking child missing/mis-indented: {plain:?}"
        );
        assert!(
            plain
                .iter()
                .any(|l| l.starts_with("  ▪ ") && l.contains("Fixing the bug"))
        );
        // Bash tool is masked to its server bucket, never the raw name.
        assert!(plain.iter().any(|l| l.contains("calling shell")));
        assert!(plain.iter().all(|l| !l.contains("Bash")));
        assert!(plain.iter().any(|l| l.contains("✓ done")));
    }

    #[test]
    fn build_tree_summary_head_counts_turns_tools_and_files() {
        let log = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"/repo/src/a.rs"}},{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done"}]}}"#,
        ]
        .join("\n");
        let plain: Vec<String> = build_tree(&log).iter().map(line_plain).collect();
        assert!(plain.iter().any(|l| l.contains("summary")));
        assert!(
            plain
                .iter()
                .any(|l| l.contains("2 turns") && l.contains("2 tool calls")),
            "turn/tool counts missing: {plain:?}"
        );
        // File-touching tool → basename in the summary (not the full path).
        assert!(
            plain
                .iter()
                .any(|l| l.contains("touched:") && l.contains("a.rs"))
        );
        assert!(plain.iter().all(|l| !l.contains("/repo/src")));
    }

    #[test]
    fn matches_query_is_case_insensitive_and_empty_safe() {
        assert!(matches_query("Fixing the Parser", "parser"));
        assert!(matches_query("Fixing the Parser", "FIX"));
        assert!(!matches_query("nothing here", "parser"));
        // An empty query never matches — so no highlight when not searching.
        assert!(!matches_query("anything", ""));
    }

    #[test]
    fn line_text_concatenates_spans() {
        let l = Line::from(vec![
            Span::raw("calling "),
            Span::styled("ganglia", Style::default().fg(pal().blue)),
        ]);
        assert_eq!(line_text(&l), "calling ganglia");
    }

    #[test]
    fn collapse_blank_runs_dedupes_separators_keeps_code_blanks() {
        let code_blank = Line::from(Span::styled("  ", Style::default().bg(pal().code_bg)))
            .style(Style::default().bg(pal().code_bg));
        let input = vec![
            Line::from("a"),
            Line::from(""),
            Line::from(""),
            Line::from("b"),
            code_blank.clone(),
            code_blank.clone(),
        ];
        let out = collapse_blank_runs(input);
        // Two separator blanks between a and b collapse to one; the two code-slab
        // blanks (bg set) are meaningful and both survive.
        assert_eq!(out.len(), 5);
        assert_eq!(line_text(&out[0]), "a");
        assert!(line_text(&out[1]).trim().is_empty());
        assert_eq!(line_text(&out[2]), "b");
        assert_eq!(out[3].style.bg, Some(pal().code_bg));
        assert_eq!(out[4].style.bg, Some(pal().code_bg));
    }

    #[test]
    fn scroll_offset_pins_tail_and_clamps() {
        // scroll = 0 follows the live tail: offset shows the last `view_h` rows.
        assert_eq!(scroll_offset(100, 20, 0), (80, 0));
        // scroll back 10 rows: offset moves up, clamped scroll unchanged.
        assert_eq!(scroll_offset(100, 20, 10), (70, 10));
        // over-scroll (Home = usize::MAX) clamps to the very top.
        assert_eq!(scroll_offset(100, 20, usize::MAX), (0, 80));
        assert_eq!(scroll_offset(100, 20, 999), (0, 80));
        // content shorter than the viewport: no scroll, offset 0.
        assert_eq!(scroll_offset(5, 20, 7), (0, 0));
        // empty content never panics.
        assert_eq!(scroll_offset(0, 20, 3), (0, 0));
    }

    #[test]
    fn scroll_target_brings_line_into_view_with_context() {
        // Match ending at row 50, 100-row transcript, 20-row viewport: sit ~3 rows
        // from the bottom → top offset 50-(20-3)=33, scroll-from-tail 80-33=47.
        assert_eq!(scroll_target(100, 20, 50), 47);
        // Match near the very top clamps: desired offset 0 → scroll = max_off.
        assert_eq!(scroll_target(100, 20, 1), 80);
        // Match at the tail needs no scroll.
        assert_eq!(scroll_target(100, 20, 100), 0);
        // Content shorter than the viewport: nothing to scroll.
        assert_eq!(scroll_target(5, 20, 3), 0);
    }

    #[test]
    fn wrapped_transcript_keeps_newest_line_visible() {
        // Render-level proof of the fix: with lines long enough to wrap, the tail
        // offset from scroll_offset must keep the NEWEST line on screen (the old
        // logical-line slice rendered from the top and clipped it off the bottom).
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let width = 10u16;
        let view_h = 4u16;
        let lines: Vec<Line<'static>> = vec![
            Line::from("aaaaaaaaaaaaaaaaa"), // 17 cols -> 2 wrapped rows at width 10
            Line::from("bbbbbbbbbbbbbbbbb"),
            Line::from("ccccccccccccccccc"),
            Line::from("NEWEST"),
        ];
        let total = measure_rows(&lines, width as usize);
        assert!(
            total > view_h as usize,
            "test needs content taller than the viewport"
        );
        let (offset, _) = scroll_offset(total, view_h as usize, 0); // follow the tail
        let mut term = Terminal::new(TestBackend::new(width, view_h)).unwrap();
        term.draw(|f| {
            let p = Paragraph::new(lines.clone())
                .wrap(Wrap { trim: false })
                .scroll((offset, 0));
            f.render_widget(p, f.area());
        })
        .unwrap();
        let buf = term.backend().buffer().clone();
        let mut seen = String::new();
        for y in 0..view_h {
            for x in 0..width {
                seen.push_str(buf[(x, y)].symbol());
            }
        }
        assert!(
            seen.contains("NEWEST"),
            "newest line was clipped by wrapping; rendered buffer:\n{seen}"
        );
    }

    #[test]
    fn sanitize_branch_keeps_git_safe_chars() {
        assert_eq!(sanitize_branch("My Project"), "My-Project");
        assert_eq!(sanitize_branch("feature/x_1.2"), "feature/x_1.2");
        assert_eq!(sanitize_branch("  --weird!! name??  "), "weird-name");
        assert_eq!(sanitize_branch(""), "");
        assert_eq!(sanitize_branch("###"), "");
    }

    #[test]
    fn default_repo_name_uses_dir_basename() {
        assert_eq!(default_repo_name(Path::new("/tmp/Cool Proj")), "Cool-Proj");
    }

    #[test]
    fn init_repo_makes_committed_repo_with_named_branch() {
        if !git_installed() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("gng-initrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!is_git_repo(&dir), "fresh dir must not be a git repo");
        init_repo(&dir, "my app").expect("init_repo should succeed");
        assert!(is_git_repo(&dir), "should be a repo after init");
        let head = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        assert!(head.status.success(), "HEAD must resolve (a commit exists)");
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "my-app");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_theme_name_resolves_to_a_palette() {
        for name in THEME_NAMES {
            assert!(named_palette(name).is_some(), "no palette for {name}");
        }
        assert!(named_palette("definitely-not-a-theme").is_none());
    }

    #[test]
    fn set_base_line_switches_and_preserves_overrides() {
        let out = set_base_line("base = \"dark\"\naccent = \"#ff8800\"\n", "dracula");
        assert!(out.contains("base = \"dracula\""), "{out}");
        assert!(out.contains("accent = \"#ff8800\""), "override lost: {out}");
        assert_eq!(out.matches("base = ").count(), 1, "duplicate base: {out}");
        let out2 = set_base_line("accent = \"#111111\"\n", "nord");
        assert!(out2.starts_with("base = \"nord\""), "{out2}");
        assert!(out2.contains("accent = \"#111111\""));
    }
}
