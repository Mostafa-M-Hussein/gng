//! `gng recall import` (no `--from`) — an interactive TTY picker for
//! cross-project memory import. Two steps: choose a source ganglion, then
//! multi-select the engrams to copy into the current project. The actual write
//! (with provenance tags + idempotence) is `recall_cli::import_entries`, so the
//! picker and the flag-driven CLI stay in lockstep.

use anyhow::{Result, anyhow};
use std::io::{self, IsTerminal};

use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph},
};

use crate::local_memory::{self, LocalMemoryEntry};
use crate::recall_cli;

const INK: Color = Color::Rgb(230, 226, 218);
const MUTED: Color = Color::Rgb(150, 150, 150);
const FAINT: Color = Color::Rgb(105, 115, 125);
const ACCENT: Color = Color::Rgb(233, 161, 95);
const GREEN: Color = Color::Rgb(46, 158, 91);

#[derive(PartialEq)]
enum Stage {
    PickSource,
    PickEngrams,
}

struct Picker {
    dest: String,
    ganglia: Vec<String>,
    src_cursor: usize,
    source: String,
    entries: Vec<LocalMemoryEntry>,
    marked: Vec<bool>,
    already: std::collections::HashSet<String>,
    cursor: usize,
    stage: Stage,
    quit: bool,
    /// Set once an import runs — printed after the terminal is restored.
    result: Option<(usize, usize)>,
}

/// Entry point from `recall_cli::run` when `--from` is omitted.
pub fn run(to: Option<&str>) -> Result<()> {
    let dest = match to {
        Some(t) => t.to_string(),
        None => recall_cli::current_project()?,
    };
    let ganglia: Vec<String> = recall_cli::list_ganglia()?
        .into_iter()
        .filter(|g| g != &dest)
        .collect();
    if ganglia.is_empty() {
        println!("(no other ganglia to import from — see `gng recall list`)");
        return Ok(());
    }
    if !io::stdout().is_terminal() || !io::stdin().is_terminal() {
        return Err(anyhow!(
            "`gng recall import` without --from needs an interactive terminal.\n\
             Pass --from <ganglion> to import non-interactively."
        ));
    }

    let mut picker = Picker {
        dest,
        ganglia,
        src_cursor: 0,
        source: String::new(),
        entries: Vec::new(),
        marked: Vec::new(),
        already: std::collections::HashSet::new(),
        cursor: 0,
        stage: Stage::PickSource,
        quit: false,
        result: None,
    };

    run_ui(&mut picker)?;

    // Terminal is restored here — report on the normal screen.
    match picker.result {
        Some((imported, skipped)) => {
            let tail = if skipped > 0 {
                format!(" ({skipped} already imported, skipped)")
            } else {
                String::new()
            };
            println!(
                "imported {imported} engram(s) from '{}' → '{}'{tail}",
                picker.source, picker.dest
            );
        }
        None => println!("(nothing imported)"),
    }
    Ok(())
}

struct TermGuard;
impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

fn run_ui(p: &mut Picker) -> Result<()> {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
        prev_hook(info);
    }));
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen)?;
    let _guard = TermGuard;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;

    while !p.quit {
        terminal.draw(|f| draw(f, p))?;
        if let Event::Key(key) = event::read()?
            && key.kind != KeyEventKind::Release
        {
            handle_key(p, key.code, key.modifiers);
        }
    }
    Ok(())
}

/// Load the selected source's engrams into the picker and move to step 2.
fn open_source(p: &mut Picker) {
    let Some(src) = p.ganglia.get(p.src_cursor).cloned() else {
        return;
    };
    let mut entries = local_memory::load_all(&src).unwrap_or_default();
    entries.sort_by(|a, b| b.created_at.cmp(&a.created_at)); // newest first
    p.already = recall_cli::imported_src_ids(&p.dest);
    p.marked = vec![false; entries.len()];
    p.entries = entries;
    p.source = src;
    p.cursor = 0;
    p.stage = Stage::PickEngrams;
}

fn handle_key(p: &mut Picker, code: KeyCode, mods: KeyModifiers) {
    if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
        p.quit = true;
        return;
    }
    match p.stage {
        Stage::PickSource => match code {
            KeyCode::Char('q') | KeyCode::Esc => p.quit = true,
            KeyCode::Down | KeyCode::Char('j') => {
                if p.src_cursor + 1 < p.ganglia.len() {
                    p.src_cursor += 1;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => p.src_cursor = p.src_cursor.saturating_sub(1),
            KeyCode::Enter => open_source(p),
            _ => {}
        },
        Stage::PickEngrams => match code {
            KeyCode::Char('q') => p.quit = true,
            KeyCode::Esc => p.stage = Stage::PickSource, // back to source list
            KeyCode::Down | KeyCode::Char('j') => {
                if p.cursor + 1 < p.entries.len() {
                    p.cursor += 1;
                }
            }
            KeyCode::Up | KeyCode::Char('k') => p.cursor = p.cursor.saturating_sub(1),
            KeyCode::Char(' ') => {
                if let Some(m) = p.marked.get_mut(p.cursor) {
                    *m = !*m;
                }
            }
            KeyCode::Char('a') => {
                // Toggle-all over the engrams not already imported.
                let all_on = p
                    .entries
                    .iter()
                    .zip(&p.marked)
                    .all(|(e, m)| p.already.contains(&e.id) || *m);
                for (e, m) in p.entries.iter().zip(p.marked.iter_mut()) {
                    *m = !all_on && !p.already.contains(&e.id);
                }
            }
            KeyCode::Enter => {
                let picked: Vec<LocalMemoryEntry> = p
                    .entries
                    .iter()
                    .zip(&p.marked)
                    .filter(|(_, m)| **m)
                    .map(|(e, _)| e.clone())
                    .collect();
                if !picked.is_empty() {
                    let res =
                        recall_cli::import_entries(&p.source, &p.dest, &picked).unwrap_or((0, 0));
                    p.result = Some(res);
                }
                p.quit = true;
            }
            _ => {}
        },
    }
}

fn draw(f: &mut Frame, p: &Picker) {
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Min(3),    // list
            Constraint::Length(1), // help
        ])
        .split(f.area());

    match p.stage {
        Stage::PickSource => draw_sources(f, root, p),
        Stage::PickEngrams => draw_engrams(f, root, p),
    }
}

fn draw_sources(f: &mut Frame, root: std::rc::Rc<[Rect]>, p: &Picker) {
    let header = format!(" import into  {}  — pick a source ganglion ", p.dest);
    f.render_widget(
        Paragraph::new(Span::styled(
            header,
            Style::default().fg(INK).add_modifier(Modifier::BOLD),
        )),
        root[0],
    );
    let items: Vec<ListItem> = p
        .ganglia
        .iter()
        .map(|g| {
            ListItem::new(Line::from(Span::styled(
                g.clone(),
                Style::default().fg(INK),
            )))
        })
        .collect();
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(" ganglia "))
        .highlight_style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
        .highlight_symbol("▸ ");
    let mut st = ListState::default();
    st.select(Some(p.src_cursor));
    f.render_stateful_widget(list, root[1], &mut st);
    f.render_widget(
        Paragraph::new(Span::styled(
            " ↑↓ move · Enter open · q quit ",
            Style::default().fg(MUTED),
        )),
        root[2],
    );
}

fn draw_engrams(f: &mut Frame, root: std::rc::Rc<[Rect]>, p: &Picker) {
    let marked = p.marked.iter().filter(|m| **m).count();
    let header = format!(
        " {}  →  {}   ({} selected of {}) ",
        p.source,
        p.dest,
        marked,
        p.entries.len()
    );
    f.render_widget(
        Paragraph::new(Span::styled(
            header,
            Style::default().fg(INK).add_modifier(Modifier::BOLD),
        )),
        root[0],
    );
    let items: Vec<ListItem> = p
        .entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let imported = p.already.contains(&e.id);
            let checked = p.marked.get(i).copied().unwrap_or(false);
            let box_ = if imported {
                "·"
            } else if checked {
                "x"
            } else {
                " "
            };
            let when = e.created_at.get(0..10).unwrap_or("");
            let cat = if e.category.is_empty() {
                String::new()
            } else {
                format!("  [{}]", e.category)
            };
            let text = truncate(&e.text, 78);
            let fg = if imported {
                FAINT
            } else if checked {
                GREEN
            } else {
                INK
            };
            let suffix = if imported { "  (imported)" } else { "" };
            ListItem::new(Line::from(vec![
                Span::styled(format!("[{box_}] "), Style::default().fg(fg)),
                Span::styled(format!("{when} "), Style::default().fg(FAINT)),
                Span::styled(text, Style::default().fg(fg)),
                Span::styled(cat, Style::default().fg(FAINT)),
                Span::styled(suffix, Style::default().fg(FAINT)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(" engrams "))
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▸");
    let mut st = ListState::default();
    if !p.entries.is_empty() {
        st.select(Some(p.cursor));
    }
    f.render_stateful_widget(list, root[1], &mut st);
    f.render_widget(
        Paragraph::new(Span::styled(
            " ↑↓ move · Space mark · a all · Enter import · Esc back · q quit ",
            Style::default().fg(MUTED),
        )),
        root[2],
    );
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.replace('\n', " ")
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{}…", cut.replace('\n', " "))
    }
}
