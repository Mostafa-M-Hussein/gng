//! Pure rendering of a `book::Book` into plain terminal lines.
//!
//! This layer knows nothing about TTYs, pagers, or ratatui — it just turns a
//! `Book` into `Vec<String>` lines wrapped to a given width, so both the
//! interactive pager (`book_pager.rs`) and the non-TTY plain-text fallback
//! (`gg book` in `main.rs`) can share one tested code path.

use super::book::Book;

const MIN_WIDTH: usize = 20;

/// Render a book's preface + (sub-grouped, numbered, timestamped) chapters
/// into lines wrapped to `width` columns. Mirrors the sub-grouping behavior
/// of `book::render_chapters`, but wraps body text and includes the
/// timestamp/sha7 per chapter that `gg show` currently drops.
pub fn render_lines(book: &Book, width: usize) -> Vec<String> {
    let width = width.max(MIN_WIDTH);
    let mut lines = Vec::new();

    if !book.preface.is_empty() {
        lines.push("Why:".to_string());
        for line in book.preface.lines() {
            lines.extend(wrap_line(line, width));
        }
        lines.push(String::new());
    }

    if book.chapters.is_empty() {
        if lines.is_empty() {
            lines.push("(no chapters)".to_string());
        }
        return lines;
    }

    lines.push(format!("Chapters ({}):", book.chapters.len()));
    let mut last_sub: Option<&str> = None;
    for (i, c) in book.chapters.iter().enumerate() {
        if c.sub.as_deref() != last_sub {
            lines.push(String::new());
            if let Some(name) = c.sub.as_deref() {
                lines.push(format!("  {name}:"));
            }
            last_sub = c.sub.as_deref();
        }
        let sha7: String = c.head_ref.chars().take(7).collect();
        lines.push(format!("  {}. {} \u{2014} {}", i + 1, c.ts, sha7));
        let body_width = width.saturating_sub(4).max(MIN_WIDTH);
        for para_line in c.text.lines() {
            for wrapped in wrap_line(para_line, body_width) {
                if wrapped.is_empty() {
                    lines.push(String::new());
                } else {
                    lines.push(format!("     {wrapped}"));
                }
            }
        }
    }
    lines
}

/// Greedy word-wrap of a single (already-newline-split) line to `width`
/// columns. Preserves an empty input line as a single blank output line.
fn wrap_line(s: &str, width: usize) -> Vec<String> {
    if s.trim().is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        if cur.is_empty() {
            cur.push_str(word);
        } else if cur.chars().count() + 1 + word.chars().count() <= width {
            cur.push(' ');
            cur.push_str(word);
        } else {
            out.push(std::mem::take(&mut cur));
            cur.push_str(word);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ganglion::book::Chapter;

    fn ch(ts: &str, sha: &str, text: &str) -> Chapter {
        Chapter {
            ts: ts.into(),
            head_ref: sha.into(),
            text: text.into(),
            tags: vec![],
            sub: None,
        }
    }

    fn ch_sub(ts: &str, sha: &str, text: &str, sub: &str) -> Chapter {
        Chapter {
            sub: Some(sub.into()),
            ..ch(ts, sha, text)
        }
    }

    #[test]
    fn render_lines_empty_book_is_graceful() {
        let book = Book {
            preface: String::new(),
            chapters: vec![],
        };
        let lines = render_lines(&book, 80);
        assert_eq!(lines, vec!["(no chapters)".to_string()]);
    }

    #[test]
    fn render_lines_preface_only_book() {
        let book = Book {
            preface: "Why: capture reasoning the diff can't show.".to_string(),
            chapters: vec![],
        };
        let lines = render_lines(&book, 80);
        assert_eq!(lines[0], "Why:");
        assert!(lines.contains(&"Why: capture reasoning the diff can't show.".to_string()));
        assert!(!lines.iter().any(|l| l.starts_with("Chapters")));
    }

    #[test]
    fn render_lines_preface_and_sub_grouped_chapters() {
        let book = Book {
            preface: "Why: grouping matters.".to_string(),
            chapters: vec![
                ch("2026-07-02T10:00:00Z", "abc1234", "flat chapter"),
                ch_sub(
                    "2026-07-02T10:05:00Z",
                    "def5678",
                    "first in auth-flow",
                    "auth-flow",
                ),
                ch_sub(
                    "2026-07-02T10:10:00Z",
                    "ghi9012",
                    "second in auth-flow",
                    "auth-flow",
                ),
                ch("2026-07-02T10:15:00Z", "jkl3456", "back to ungrouped"),
            ],
        };
        let lines = render_lines(&book, 80);

        assert_eq!(lines[0], "Why:");
        assert!(lines.contains(&"Chapters (4):".to_string()));
        assert!(lines.contains(&"  auth-flow:".to_string()));
        assert_eq!(lines.iter().filter(|l| *l == "  auth-flow:").count(), 1);

        assert!(
            lines
                .iter()
                .any(|l| l == "  1. 2026-07-02T10:00:00Z \u{2014} abc1234")
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "  2. 2026-07-02T10:05:00Z \u{2014} def5678")
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "  3. 2026-07-02T10:10:00Z \u{2014} ghi9012")
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "  4. 2026-07-02T10:15:00Z \u{2014} jkl3456")
        );

        assert!(lines.contains(&"     flat chapter".to_string()));
        assert!(lines.contains(&"     back to ungrouped".to_string()));

        // sub header appears once between chapter 1 and chapter 2, not repeated for chapter 3.
        let idx_sub = lines.iter().position(|l| l == "  auth-flow:").unwrap();
        let idx_ch2 = lines
            .iter()
            .position(|l| l == "  2. 2026-07-02T10:05:00Z \u{2014} def5678")
            .unwrap();
        assert!(idx_sub < idx_ch2);
    }

    #[test]
    fn render_lines_wraps_long_body_text() {
        let long_text = "one two three four five six seven eight nine ten eleven twelve";
        let book = Book {
            preface: String::new(),
            chapters: vec![ch("2026-07-02T10:00:00Z", "abc1234", long_text)],
        };
        let lines = render_lines(&book, 30);
        let body_lines: Vec<&String> = lines.iter().filter(|l| l.starts_with("     ")).collect();
        assert!(
            body_lines.len() > 1,
            "expected wrapping to produce multiple lines, got {body_lines:?}"
        );
        for l in &body_lines {
            assert!(l.chars().count() <= 30, "line too wide: {l:?}");
        }
    }

    #[test]
    fn render_lines_respects_minimum_width() {
        let book = Book {
            preface: String::new(),
            chapters: vec![ch("2026-07-02T10:00:00Z", "abc1234", "short")],
        };
        // width of 1 should not panic and should clamp to MIN_WIDTH internally.
        let lines = render_lines(&book, 1);
        assert!(!lines.is_empty());
    }
}
