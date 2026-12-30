use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chapter {
    pub ts: String,
    pub head_ref: String,
    pub text: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Sub-feature name this chapter belongs to (intra-book grouping). `None` = ungrouped,
    /// same as every chapter today. `#[serde(default)]` so old journal lines deserialize fine.
    #[serde(default)]
    pub sub: Option<String>,
}

#[derive(Debug, Clone)]
pub struct BookMeta {
    pub name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Book {
    pub preface: String,
    pub chapters: Vec<Chapter>,
}

const CHAPTERS_HEADING: &str = "## Chapters";

/// Render chapters + preface into the Ganglia book format (markdown).
pub fn assemble(chapters: &[Chapter], preface: &str, meta: &BookMeta) -> String {
    let mut s = String::new();
    s.push_str(&format!("# {}\n", meta.name));
    if !preface.is_empty() {
        s.push_str(&format!("\n{}\n", preface.trim_end()));
    }
    s.push_str(&format!("\n{CHAPTERS_HEADING}\n"));
    // Emit a "#### <name>" transition marker only when `sub` changes from the previous
    // chapter (including back to `None`, marked "#### (none)"). If every chapter is
    // `sub: None` throughout, `last_sub` never changes and no marker line is ever emitted —
    // output is byte-identical to the pre-sub-feature format for any all-None book.
    let mut last_sub: Option<&str> = None;
    for c in chapters {
        if c.sub.as_deref() != last_sub {
            let marker = c.sub.as_deref().unwrap_or("(none)");
            s.push_str(&format!("\n#### {marker}\n"));
            last_sub = c.sub.as_deref();
        }
        // head_ref rendered in full so parse() is lossless.
        s.push_str(&format!(
            "\n### {} \u{00b7} {}\n{}\n",
            c.ts,
            c.head_ref,
            c.text.trim_end()
        ));
    }
    s
}

/// Inverse of `assemble` (lossless on preface + chapter ts/head_ref/text).
pub fn parse(md: &str) -> Book {
    let lines = md.lines().peekable();
    // Title line ("# ...") is discarded; preface is everything up to "## Chapters".
    let mut preface_lines: Vec<&str> = Vec::new();
    let mut saw_title = false;
    let mut in_preface = false;
    let mut chapter_section: Vec<&str> = Vec::new();
    let mut in_chapters = false;

    for line in lines {
        if !in_chapters && line.trim() == CHAPTERS_HEADING {
            in_chapters = true;
            continue;
        }
        if in_chapters {
            chapter_section.push(line);
            continue;
        }
        if !saw_title && line.starts_with("# ") {
            saw_title = true;
            in_preface = true;
            continue;
        }
        if in_preface {
            preface_lines.push(line);
        }
    }

    let preface = preface_lines.join("\n").trim().to_string();

    let mut chapters = Vec::new();
    let mut cur_header: Option<(String, String)> = None;
    let mut cur_body: Vec<&str> = Vec::new();
    // `cur_sub` tracks the running "#### <name>" marker state; `cur_chapter_sub` is the value
    // captured onto the chapter currently being accumulated (frozen at the point its "### "
    // header was seen, same as `assemble` freezes it per-chapter).
    let mut cur_sub: Option<String> = None;
    let mut cur_chapter_sub: Option<String> = None;
    let flush = |header: &Option<(String, String)>,
                 body: &[&str],
                 sub: &Option<String>,
                 out: &mut Vec<Chapter>| {
        if let Some((ts, head_ref)) = header {
            out.push(Chapter {
                ts: ts.clone(),
                head_ref: head_ref.clone(),
                text: body.join("\n").trim().to_string(),
                tags: vec![],
                sub: sub.clone(),
            });
        }
    };
    // A "### " line is a real chapter header iff it carries the " · " separator that
    // `assemble` always writes between ts and head_ref (even when head_ref is empty —
    // `git_head` legitimately returns "" with no commits). A body line that merely starts
    // with "### " (no separator, e.g. a markdown heading inside chapter text) is NOT
    // treated as a new chapter — it stays part of the current chapter's body.
    fn is_chapter_header(line: &str) -> bool {
        line.strip_prefix("### ")
            .is_some_and(|rest| rest.split_once(" \u{00b7} ").is_some())
    }

    let mut i = 0;
    while i < chapter_section.len() {
        let line = chapter_section[i];
        // Sub-marker: recognized only when immediately followed (skipping blank lines) by a
        // real chapter header. Otherwise "#### <name>" is ordinary body text, not a marker.
        // Edge case (deferred, matches the pre-existing "###"/"####"-in-body fragility): a
        // chapter whose LAST body line is "#### x" immediately followed by the next
        // chapter's no-marker header is still mistaken for a real marker.
        if let Some(rest) = line.strip_prefix("#### ") {
            let mut j = i + 1;
            while j < chapter_section.len() && chapter_section[j].trim().is_empty() {
                j += 1;
            }
            if j < chapter_section.len() && is_chapter_header(chapter_section[j]) {
                let name = rest.trim();
                cur_sub = if name == "(none)" {
                    None
                } else {
                    Some(name.to_string())
                };
                i += 1;
                continue;
            }
            // Not followed by a real header — ordinary body text; fall through.
        }
        if is_chapter_header(line) {
            let rest = line.strip_prefix("### ").unwrap();
            let (ts, head_ref) = rest.split_once(" \u{00b7} ").unwrap();
            let ts = ts.trim();
            let head_ref = head_ref.trim();
            flush(&cur_header, &cur_body, &cur_chapter_sub, &mut chapters);
            cur_body.clear();
            cur_header = Some((ts.to_string(), head_ref.to_string()));
            cur_chapter_sub = cur_sub.clone();
            i += 1;
            continue;
        }
        if cur_header.is_some() {
            cur_body.push(line);
        }
        i += 1;
    }
    flush(&cur_header, &cur_body, &cur_chapter_sub, &mut chapters);

    Book { preface, chapters }
}

/// Render a book's chapters for `gg show`: a numbered list, bucketed into sections by
/// first-appearance order of `sub` (contiguous runs get one header, not repeated). Chapters
/// with `sub: None` print with no header, exactly as the pre-sub-feature flat list did. A
/// book where every chapter is `sub: None` renders byte-identical to that flat list (the
/// grouping check never fires since `last_sub` never changes).
pub fn render_chapters(chapters: &[Chapter]) -> String {
    let mut s = String::new();
    let mut last_sub: Option<&str> = None;
    for (i, c) in chapters.iter().enumerate() {
        if c.sub.as_deref() != last_sub {
            if i > 0 {
                s.push('\n');
            }
            if let Some(name) = c.sub.as_deref() {
                s.push_str(&format!("  {name}:\n"));
            }
            last_sub = c.sub.as_deref();
        }
        let inline_suffix = if c.tags.iter().any(|t| t == "inline") {
            " (inline)"
        } else {
            ""
        };
        s.push_str(&format!("  {}. {}{}\n", i + 1, c.text, inline_suffix));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn assemble_parse_round_trip() {
        let chapters = vec![
            ch(
                "2026-07-02T10:00:00Z",
                "abc1234",
                "Chose sidecar journal over inline markers.",
            ),
            ch(
                "2026-07-02T10:05:00Z",
                "def5678",
                "HEAD-advanced gate dedups repeated Stop events.",
            ),
        ];
        let meta = BookMeta {
            name: "the book".into(),
        };
        let md = assemble(
            &chapters,
            "Why: capture reasoning the diff can't show.",
            &meta,
        );
        let book = parse(&md);
        assert_eq!(book.preface, "Why: capture reasoning the diff can't show.");
        assert_eq!(book.chapters, chapters);
    }

    #[test]
    fn parse_tolerates_no_chapters() {
        let md = assemble(&[], "Just a preface.", &BookMeta { name: "x".into() });
        let book = parse(&md);
        assert_eq!(book.preface, "Just a preface.");
        assert!(book.chapters.is_empty());
    }

    #[test]
    fn assemble_all_none_sub_is_byte_identical_to_pre_subfeature_format() {
        // Guards the backward-compat claim literally: exact expected string, not just
        // round-trip equality, so a stray "#### " marker for an all-None book would fail
        // this test even if parse() happened to tolerate it.
        let chapters = vec![ch(
            "2026-07-02T10:00:00Z",
            "abc1234",
            "Chose sidecar journal over inline markers.",
        )];
        let meta = BookMeta {
            name: "the book".into(),
        };
        let md = assemble(&chapters, "Why: capture reasoning.", &meta);
        assert_eq!(
            md,
            "# the book\n\nWhy: capture reasoning.\n\n## Chapters\n\n### 2026-07-02T10:00:00Z \u{00b7} abc1234\nChose sidecar journal over inline markers.\n"
        );
        assert!(!md.contains("####"));
    }

    #[test]
    fn assemble_parse_round_trip_with_sub_groups() {
        let chapters = vec![
            ch("2026-07-02T10:00:00Z", "abc1234", "flat chapter"),
            ch_sub("2026-07-02T10:05:00Z", "def5678", "first in a", "a"),
            ch_sub("2026-07-02T10:10:00Z", "ghi9012", "second in a", "a"),
            ch_sub("2026-07-02T10:15:00Z", "jkl3456", "first in b", "b"),
            ch("2026-07-02T10:20:00Z", "mno7890", "back to none"),
        ];
        let meta = BookMeta {
            name: "the book".into(),
        };
        let md = assemble(&chapters, "preface", &meta);
        let book = parse(&md);
        assert_eq!(book.chapters, chapters);
        assert_eq!(
            book.chapters
                .iter()
                .map(|c| c.sub.clone())
                .collect::<Vec<_>>(),
            vec![
                None,
                Some("a".into()),
                Some("a".into()),
                Some("b".into()),
                None
            ]
        );
    }

    #[test]
    fn assemble_single_sub_book_emits_exactly_one_marker_no_trailing_none() {
        let chapters = vec![
            ch_sub("2026-07-02T10:00:00Z", "abc1234", "one", "x"),
            ch_sub("2026-07-02T10:05:00Z", "def5678", "two", "x"),
        ];
        let meta = BookMeta {
            name: "the book".into(),
        };
        let md = assemble(&chapters, "", &meta);
        assert_eq!(md.matches("#### ").count(), 1);
        assert!(md.contains("#### x"));
        assert!(!md.contains("#### (none)"));
        // marker precedes the first chapter header
        let marker_pos = md.find("#### x").unwrap();
        let first_header_pos = md.find("### 2026-07-02T10:00:00Z").unwrap();
        assert!(marker_pos < first_header_pos);
    }

    #[test]
    fn parse_tolerates_dangling_sub_marker_with_no_chapters() {
        let md = "# x\n\n## Chapters\n\n#### orphan-section\n";
        let book = parse(md);
        assert!(book.chapters.is_empty());
    }

    #[test]
    fn render_chapters_all_none_matches_pre_subfeature_flat_list() {
        let chapters = vec![
            ch("2026-07-02T10:00:00Z", "abc1234", "first"),
            ch("2026-07-02T10:05:00Z", "def5678", "second"),
        ];
        assert_eq!(
            render_chapters(&chapters),
            "  1. first\n  2. second\n",
            "an all-None book must render identically to the pre-sub-feature numbered list"
        );
    }

    #[test]
    fn render_chapters_tags_inline_marker_chapters_cosmetically() {
        let mut cli = ch("2026-07-02T10:00:00Z", "abc1234", "cli-authored chapter");
        let mut marker = ch("2026-07-02T10:05:00Z", "def5678", "marker-authored chapter");
        marker.tags = vec!["inline".to_string()];
        cli.tags = vec![];
        let rendered = render_chapters(&[cli, marker]);
        assert_eq!(
            rendered,
            "  1. cli-authored chapter\n  2. marker-authored chapter (inline)\n"
        );
    }

    #[test]
    fn render_chapters_groups_by_first_appearance_order_of_sub() {
        let chapters = vec![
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
        ];
        let out = render_chapters(&chapters);
        // one header for the contiguous auth-flow run, not repeated
        assert_eq!(out.matches("auth-flow:").count(), 1);
        // numbering stays continuous across section boundaries
        assert!(out.contains("  1. flat chapter\n"));
        assert!(out.contains("  auth-flow:\n  2. first in auth-flow\n"));
        assert!(out.contains("  3. second in auth-flow\n"));
        assert!(out.contains("  4. back to ungrouped\n"));
        // no stray "none:" section header on the return-to-ungrouped chapter
        assert!(!out.to_lowercase().contains("none:"));
    }

    #[test]
    fn parse_hardening_body_line_starting_with_hash_hash_hash_stays_in_body() {
        // A chapter whose *text* happens to contain a line starting "### " (but without the
        // " · " separator that makes a real header) must round-trip intact as body text, not
        // get mis-parsed as a new chapter boundary.
        let chapters = vec![ch(
            "2026-07-02T10:00:00Z",
            "abc1234",
            "intro line\n### heading-that-looks-like-a-header\nmore body text",
        )];
        let meta = BookMeta {
            name: "the book".into(),
        };
        let md = assemble(&chapters, "", &meta);
        let book = parse(&md);
        assert_eq!(book.chapters, chapters);
        assert_eq!(book.chapters.len(), 1);
    }

    #[test]
    fn parse_accepts_empty_head_ref_header() {
        // `git_head` legitimately returns "" (no commits yet / git unavailable) and
        // `assemble` still writes the " · " separator in that case. `parse` must not
        // require head_ref to be non-empty to recognize the chapter header.
        let chapters = vec![ch(
            "2026-07-02T10:00:00Z",
            "",
            "Chapter recorded before the first commit.",
        )];
        let meta = BookMeta {
            name: "the book".into(),
        };
        let md = assemble(&chapters, "", &meta);
        let book = parse(&md);
        assert_eq!(book.chapters.len(), 1);
        assert_eq!(book.chapters, chapters);
        assert_eq!(book.chapters[0].head_ref, "");
    }

    #[test]
    fn parse_keeps_hash4_line_in_chapter_body() {
        // A chapter body line that starts "#### " but is NOT immediately followed (skipping
        // blanks) by a real "### <ts> · <ref>" header is ordinary prose, not a sub-marker.
        // It must round-trip intact and must not mutate `cur_sub` / leak into a later
        // chapter's `sub`.
        let chapters = vec![
            ch_sub(
                "2026-07-02T10:00:00Z",
                "abc1234",
                "intro line\n#### not a real marker\nmore body text",
                "a",
            ),
            ch_sub("2026-07-02T10:05:00Z", "def5678", "next chapter body", "a"),
        ];
        let meta = BookMeta {
            name: "the book".into(),
        };
        let md = assemble(&chapters, "", &meta);
        let book = parse(&md);
        assert_eq!(book.chapters, chapters);
        assert_eq!(
            book.chapters[0].text,
            "intro line\n#### not a real marker\nmore body text"
        );
        assert_eq!(book.chapters[0].sub, Some("a".to_string()));
        assert_eq!(book.chapters[1].sub, Some("a".to_string()));
    }
}
