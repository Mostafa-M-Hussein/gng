use super::{Ganglion, read_all, timeline};
use crate::textscore::keyword_score;
use anyhow::Result;
use std::path::Path;

/// One scored chapter (or preface, or whole-blob fallback) hit.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Hit {
    pub feature_name: String,
    pub feature_id: String,
    /// "" for a preface hit or a non-book whole-blob fallback hit.
    pub chapter_ts: String,
    pub head_ref: String,
    pub text: String,
    pub score: f32,
}

/// Lazy scan across every captured Ganglion: parse each `notes` as a book,
/// score the preface (pseudo-chapter, ts="") and every chapter via
/// `textscore::keyword_score`, keep score > 0, sort desc(score) then
/// desc(chapter_ts), truncate to `limit`. No persisted index, no network.
pub fn recall(repo: &Path, query: &str, limit: usize) -> Result<Vec<Hit>> {
    let gs = timeline(read_all(repo)?);
    let mut hits: Vec<Hit> = Vec::new();

    for g in &gs {
        let Some(notes) = g.notes.as_deref() else {
            continue;
        };
        if notes.trim().is_empty() {
            continue;
        }
        let book = super::book::parse(notes);
        if book.chapters.is_empty() {
            // Non-book / hand-typed notes: score as one whole-blob pseudo-chapter.
            let score = keyword_score(notes, query);
            if score > 0.0 {
                hits.push(hit_from(g, "", score, notes));
            }
            continue;
        }
        if !book.preface.is_empty() {
            let score = keyword_score(&book.preface, query);
            if score > 0.0 {
                hits.push(hit_from(g, "", score, &book.preface));
            }
        }
        for c in &book.chapters {
            let score = keyword_score(&c.text, query);
            if score > 0.0 {
                hits.push(hit_from(g, &c.ts, score, &c.text));
            }
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.chapter_ts.cmp(&a.chapter_ts))
    });
    hits.truncate(limit);
    Ok(hits)
}

fn hit_from(g: &Ganglion, chapter_ts: &str, score: f32, text: &str) -> Hit {
    Hit {
        feature_name: g.name.clone(),
        feature_id: g.id.clone(),
        chapter_ts: chapter_ts.to_string(),
        head_ref: g.head_ref.clone(),
        text: text.to_string(),
        score,
    }
}

fn truncate_text(s: &str, max: usize) -> String {
    let s = s.replace('\n', " ");
    if s.chars().count() > max {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    } else {
        s
    }
}

/// Render hits as either the compact text form (feature name/id, chapter
/// timestamp/sha, score, truncated text, and a `cite:` pointer) or as a
/// `--json` array with the same fields.
pub fn render(hits: &[Hit], json: bool) -> String {
    if json {
        return serde_json::to_string_pretty(hits).unwrap_or_else(|_| "[]".to_string());
    }
    if hits.is_empty() {
        return "No matches. Capture a feature first: gng gg save".to_string();
    }
    let mut out = String::new();
    for h in hits {
        let short = &h.head_ref[..7.min(h.head_ref.len())];
        out.push_str(&format!("{} ({})\n", h.feature_name, h.feature_id));
        if h.chapter_ts.is_empty() {
            out.push_str(&format!("  · {short}\n"));
        } else {
            out.push_str(&format!("  {} · {short}\n", h.chapter_ts));
        }
        out.push_str(&format!("  score: {:.2}\n", h.score));
        out.push_str(&format!("  {}\n", truncate_text(&h.text, 200)));
        out.push_str(&format!("  cite: gng gg show {}\n\n", h.feature_name));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ganglion::book::{BookMeta, Chapter};
    use crate::ganglion::{State, write_descriptor};

    fn ganglion(id: &str, name: &str, created_at: &str, notes: Option<String>) -> Ganglion {
        Ganglion {
            id: id.to_string(),
            name: name.to_string(),
            summary: String::new(),
            created_at: created_at.to_string(),
            base_ref: String::new(),
            branch: format!("ganglion/{name}"),
            head_ref: "deadbeef1234567".to_string(),
            symbols: vec![],
            parent: None,
            intent: None,
            include_files: vec![],
            exclude_symbols: vec![],
            notes,
            state: State::Present,
        }
    }

    fn book_notes(name: &str, preface: &str, chapters: &[(&str, &str, &str)]) -> String {
        let chs: Vec<Chapter> = chapters
            .iter()
            .map(|(ts, sha, text)| Chapter {
                ts: ts.to_string(),
                head_ref: sha.to_string(),
                text: text.to_string(),
                tags: vec![],
                sub: None,
            })
            .collect();
        super::super::book::assemble(
            &chs,
            preface,
            &BookMeta {
                name: name.to_string(),
            },
        )
    }

    fn setup(dir: &Path, gs: &[Ganglion]) {
        for g in gs {
            write_descriptor(dir, g).unwrap();
        }
    }

    #[test]
    fn recall_hits_the_right_chapter() {
        let dir = tempfile::tempdir().unwrap();
        let notes = book_notes(
            "auth-refresh",
            "Why we did this.",
            &[
                (
                    "2026-06-30T10:00:00Z",
                    "aaa1111",
                    "Decided to use retry backoff for tokens.",
                ),
                (
                    "2026-06-30T11:00:00Z",
                    "aaa2222",
                    "Unrelated chapter about logging.",
                ),
            ],
        );
        setup(
            dir.path(),
            &[ganglion(
                "gg_1",
                "auth-refresh",
                "2026-06-30T11:00:00Z",
                Some(notes),
            )],
        );

        let hits = recall(dir.path(), "retry backoff", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].feature_name, "auth-refresh");
        assert_eq!(hits[0].chapter_ts, "2026-06-30T10:00:00Z");
        assert!(hits[0].text.contains("retry backoff"));
    }

    #[test]
    fn recall_scores_rank_desc() {
        let dir = tempfile::tempdir().unwrap();
        let notes = book_notes(
            "feat-a",
            "",
            &[
                ("2026-06-30T10:00:00Z", "aaa1111", "alpha mentioned once"),
                (
                    "2026-06-30T11:00:00Z",
                    "aaa2222",
                    "alpha alpha alpha strong match",
                ),
            ],
        );
        setup(
            dir.path(),
            &[ganglion(
                "gg_1",
                "feat-a",
                "2026-06-30T11:00:00Z",
                Some(notes),
            )],
        );

        let hits = recall(dir.path(), "alpha", 5).unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits[0].score >= hits[1].score);
    }

    #[test]
    fn recall_limit_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let notes = book_notes(
            "feat-a",
            "",
            &[
                ("2026-06-30T10:00:00Z", "aaa1111", "zeta term appears here"),
                (
                    "2026-06-30T11:00:00Z",
                    "aaa2222",
                    "zeta term appears here too",
                ),
                (
                    "2026-06-30T12:00:00Z",
                    "aaa3333",
                    "zeta term appears here also",
                ),
            ],
        );
        setup(
            dir.path(),
            &[ganglion(
                "gg_1",
                "feat-a",
                "2026-06-30T12:00:00Z",
                Some(notes),
            )],
        );

        let hits = recall(dir.path(), "zeta term", 2).unwrap();
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn recall_empty_query_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let notes = book_notes(
            "feat-a",
            "preface text",
            &[("2026-06-30T10:00:00Z", "aaa1111", "some chapter text")],
        );
        setup(
            dir.path(),
            &[ganglion(
                "gg_1",
                "feat-a",
                "2026-06-30T10:00:00Z",
                Some(notes),
            )],
        );

        assert!(recall(dir.path(), "", 5).unwrap().is_empty());
        assert!(recall(dir.path(), "a", 5).unwrap().is_empty()); // token len() > 2 required
    }

    #[test]
    fn recall_tie_break_prefers_newer_ts() {
        let dir = tempfile::tempdir().unwrap();
        let notes = book_notes(
            "feat-a",
            "",
            &[
                ("2026-06-30T10:00:00Z", "aaa1111", "widget term"),
                ("2026-06-30T12:00:00Z", "aaa2222", "widget term"),
            ],
        );
        setup(
            dir.path(),
            &[ganglion(
                "gg_1",
                "feat-a",
                "2026-06-30T12:00:00Z",
                Some(notes),
            )],
        );

        let hits = recall(dir.path(), "widget term", 5).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].chapter_ts, "2026-06-30T12:00:00Z");
        assert_eq!(hits[1].chapter_ts, "2026-06-30T10:00:00Z");
    }

    #[test]
    fn recall_hand_typed_notes_scored_as_whole_blob() {
        let dir = tempfile::tempdir().unwrap();
        setup(
            dir.path(),
            &[ganglion(
                "gg_1",
                "hand-typed",
                "2026-06-30T10:00:00Z",
                Some("Just a plain freeform note about caching strategy.".to_string()),
            )],
        );

        let hits = recall(dir.path(), "caching strategy", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].chapter_ts, "");
        assert!(hits[0].text.contains("caching strategy"));
    }

    #[test]
    fn recall_none_notes_never_crashes_and_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        setup(
            dir.path(),
            &[ganglion("gg_1", "no-notes", "2026-06-30T10:00:00Z", None)],
        );

        let hits = recall(dir.path(), "anything", 5).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn recall_no_ganglion_dir_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let hits = recall(dir.path(), "anything", 5).unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn render_text_includes_cite_line() {
        let hits = vec![Hit {
            feature_name: "auth-refresh".into(),
            feature_id: "gg_1".into(),
            chapter_ts: "2026-06-30T10:00:00Z".into(),
            head_ref: "deadbeef1234567".into(),
            text: "Decided to use retry backoff.".into(),
            score: 1.0,
        }];
        let out = render(&hits, false);
        assert!(out.contains("auth-refresh"));
        assert!(out.contains("cite: gng gg show auth-refresh"));
    }

    #[test]
    fn render_empty_hits_text_message() {
        let out = render(&[], false);
        assert!(out.contains("gng gg save"));
    }

    #[test]
    fn render_json_round_trips_same_fields() {
        let hits = vec![Hit {
            feature_name: "auth-refresh".into(),
            feature_id: "gg_1".into(),
            chapter_ts: "2026-06-30T10:00:00Z".into(),
            head_ref: "deadbeef1234567".into(),
            text: "Decided to use retry backoff.".into(),
            score: 0.5,
        }];
        let out = render(&hits, true);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["feature_name"], "auth-refresh");
        assert_eq!(arr[0]["feature_id"], "gg_1");
        assert_eq!(arr[0]["chapter_ts"], "2026-06-30T10:00:00Z");
        assert_eq!(arr[0]["head_ref"], "deadbeef1234567");
        assert_eq!(arr[0]["text"], "Decided to use retry backoff.");
        assert!((arr[0]["score"].as_f64().unwrap() - 0.5).abs() < 1e-6);
    }
}
