//! Document parser: chunks external files (markdown, CSV, text) into
//! queryable `DocChunk` nodes stored in CozoDB.
//!
//! Phase 1 supported formats:
//! - `.md` / `.markdown` — chunked by heading (`#`, `##`, etc.)
//! - `.csv`              — chunked by row groups of 20 (header repeated)
//! - `.txt`, `.rst`, `.toml`, `.yaml`, `.yml`, `.json` — chunked by paragraph / 2000 chars

use std::path::Path;

/// A single chunk of a document (~200-400 tokens = 800-1600 chars).
pub struct DocChunk {
    /// `"{doc_id}_{chunk_index}"` — primary key in `doc_chunk` relation
    pub id: String,
    /// Slug derived from file path relative to project root
    pub doc_id: String,
    /// Absolute path to the source file
    pub source_file: String,
    /// Sequential index within the document
    pub chunk_index: usize,
    /// Section heading (empty for non-markdown / heading-less chunks)
    pub heading: String,
    /// Chunk text content (trimmed)
    pub text: String,
    /// Estimated token count: `text.len() / 4`
    pub token_count: usize,
    /// `"section"` | `"paragraph"` | `"table"` | `"data"`
    pub chunk_type: String,
}

/// Document-level metadata stored in `doc_meta`.
pub struct DocMeta {
    pub doc_id: String,
    pub source_file: String,
    pub title: String,
    pub chunk_count: usize,
}

/// Derive a stable doc_id from a source file path.
/// Makes path relative to `project_root`, then slugifies to `[a-zA-Z0-9_]`.
pub fn doc_id_from_path(source_file: &str, project_root: &str) -> String {
    let rel = source_file
        .strip_prefix(project_root)
        .unwrap_or(source_file)
        .trim_start_matches('/');
    let slug: String = rel
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    slug.trim_matches('_').to_string()
}

/// Parse a document file into metadata + chunks.
///
/// Returns `(DocMeta, Vec<DocChunk>)`.
pub fn parse_document(
    source_file: &str,
    project_root: &str,
) -> anyhow::Result<(DocMeta, Vec<DocChunk>)> {
    let content = std::fs::read_to_string(source_file)?;
    let ext = Path::new(source_file)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let doc_id = doc_id_from_path(source_file, project_root);
    let title = Path::new(source_file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();

    let chunks = match ext {
        "md" | "markdown" => parse_markdown(&doc_id, source_file, &content),
        "csv" => parse_csv(&doc_id, source_file, &content),
        _ => parse_text(&doc_id, source_file, &content),
    };

    let meta = DocMeta {
        doc_id,
        source_file: source_file.to_string(),
        title,
        chunk_count: chunks.len(),
    };
    Ok((meta, chunks))
}

// ============================================================================
// Internal helpers
// ============================================================================

fn make_chunk(
    doc_id: &str,
    source_file: &str,
    idx: usize,
    heading: &str,
    text: &str,
    chunk_type: &str,
) -> DocChunk {
    let clean = text.trim().to_string();
    let tokens = clean.len() / 4;
    DocChunk {
        id: format!("{}_{}", doc_id, idx),
        doc_id: doc_id.to_string(),
        source_file: source_file.to_string(),
        chunk_index: idx,
        heading: heading.to_string(),
        text: clean,
        token_count: tokens,
        chunk_type: chunk_type.to_string(),
    }
}

fn parse_markdown(doc_id: &str, source_file: &str, content: &str) -> Vec<DocChunk> {
    let mut chunks = Vec::new();
    let mut current_heading = String::new();
    let mut current_text = String::new();
    let mut idx = 0usize;

    for line in content.lines() {
        if line.starts_with('#') {
            // Flush current chunk before starting a new section
            if !current_text.trim().is_empty() {
                chunks.push(make_chunk(
                    doc_id,
                    source_file,
                    idx,
                    &current_heading,
                    &current_text,
                    "section",
                ));
                idx += 1;
                current_text.clear();
            }
            current_heading = line.trim_start_matches('#').trim().to_string();
        } else {
            current_text.push_str(line);
            current_text.push('\n');
            // Split oversized chunks at paragraph boundaries
            if current_text.len() > 1600
                && let Some(pos) = current_text.rfind("\n\n")
            {
                let part = current_text[..pos].to_string();
                if !part.trim().is_empty() {
                    chunks.push(make_chunk(
                        doc_id,
                        source_file,
                        idx,
                        &current_heading,
                        &part,
                        "section",
                    ));
                    idx += 1;
                }
                current_text = current_text[pos + 2..].to_string();
            }
        }
    }
    if !current_text.trim().is_empty() {
        chunks.push(make_chunk(
            doc_id,
            source_file,
            idx,
            &current_heading,
            &current_text,
            "section",
        ));
    }
    chunks
}

fn parse_csv(doc_id: &str, source_file: &str, content: &str) -> Vec<DocChunk> {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return vec![];
    }
    let header = lines[0];
    let data_lines = &lines[1..];
    let group_size = 20usize;
    let mut chunks = Vec::new();
    let mut idx = 0usize;

    for (group_idx, group) in data_lines.chunks(group_size).enumerate() {
        let text = format!("{}\n{}", header, group.join("\n"));
        let row_start = group_idx * group_size + 1;
        let row_end = row_start + group.len() - 1;
        let heading = format!("rows {}-{}", row_start, row_end);
        chunks.push(make_chunk(
            doc_id,
            source_file,
            idx,
            &heading,
            &text,
            "table",
        ));
        idx += 1;
    }
    chunks
}

fn parse_text(doc_id: &str, source_file: &str, content: &str) -> Vec<DocChunk> {
    let mut chunks = Vec::new();
    let mut idx = 0usize;

    for para in content.split("\n\n") {
        let trimmed = para.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() <= 1600 {
            chunks.push(make_chunk(
                doc_id,
                source_file,
                idx,
                "",
                trimmed,
                "paragraph",
            ));
            idx += 1;
        } else {
            // Split large paragraphs at byte boundaries (1600-char windows)
            let bytes = trimmed.as_bytes();
            for window in bytes.chunks(1600) {
                let s = String::from_utf8_lossy(window).to_string();
                if !s.trim().is_empty() {
                    chunks.push(make_chunk(doc_id, source_file, idx, "", &s, "paragraph"));
                    idx += 1;
                }
            }
        }
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── doc_id_from_path ──────────────────────────────────────────────────────

    #[test]
    fn doc_id_strips_project_root_prefix() {
        let id = doc_id_from_path("/proj/docs/api.md", "/proj");
        assert_eq!(id, "docs_api_md");
    }

    #[test]
    fn doc_id_replaces_non_alphanumeric_with_underscore() {
        let id = doc_id_from_path("/proj/a-b/c.d", "/proj");
        assert!(id.contains('_'));
        assert!(!id.contains('-'));
        assert!(!id.contains('.'));
    }

    #[test]
    fn doc_id_trims_leading_and_trailing_underscores() {
        let id = doc_id_from_path("/proj/", "/proj");
        assert!(!id.starts_with('_'));
        assert!(!id.ends_with('_'));
    }

    #[test]
    fn doc_id_falls_back_to_full_path_when_prefix_missing() {
        let id = doc_id_from_path("/other/file.txt", "/proj");
        assert!(id.contains("other"));
        assert!(id.contains("file"));
    }

    #[test]
    fn doc_id_plain_alphanumeric_unchanged() {
        let id = doc_id_from_path("/proj/readme", "/proj");
        assert_eq!(id, "readme");
    }

    // ── make_chunk ────────────────────────────────────────────────────────────

    #[test]
    fn make_chunk_id_is_docid_underscore_idx() {
        let c = make_chunk("mydoc", "f.md", 3, "Heading", "text", "section");
        assert_eq!(c.id, "mydoc_3");
    }

    #[test]
    fn make_chunk_token_count_is_len_div_4() {
        let text = "a".repeat(40);
        let c = make_chunk("d", "f", 0, "", &text, "paragraph");
        assert_eq!(c.token_count, 10);
    }

    #[test]
    fn make_chunk_text_is_trimmed() {
        let c = make_chunk("d", "f", 0, "", "  hello  ", "paragraph");
        assert_eq!(c.text, "hello");
    }

    #[test]
    fn make_chunk_stores_chunk_type() {
        let c = make_chunk("d", "f", 0, "", "x", "table");
        assert_eq!(c.chunk_type, "table");
    }

    // ── parse_markdown ────────────────────────────────────────────────────────

    #[test]
    fn parse_markdown_empty_content_gives_no_chunks() {
        assert!(parse_markdown("d", "f.md", "").is_empty());
    }

    #[test]
    fn parse_markdown_single_heading_and_body() {
        let md = "# Hello\nsome text\n";
        let chunks = parse_markdown("d", "f.md", md);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].heading, "Hello");
        assert_eq!(chunks[0].chunk_type, "section");
    }

    #[test]
    fn parse_markdown_multiple_headings_produce_multiple_chunks() {
        let md = "# A\ntext A\n# B\ntext B\n";
        let chunks = parse_markdown("d", "f.md", md);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].heading, "A");
        assert_eq!(chunks[1].heading, "B");
    }

    #[test]
    fn parse_markdown_heading_level_stripped() {
        let md = "## Section Two\nbody\n";
        let chunks = parse_markdown("d", "f.md", md);
        assert_eq!(chunks[0].heading, "Section Two");
    }

    #[test]
    fn parse_markdown_text_before_first_heading_gets_empty_heading() {
        let md = "preamble text\n# H\nbody\n";
        let chunks = parse_markdown("d", "f.md", md);
        // preamble becomes first chunk with empty heading
        let preamble = chunks.iter().find(|c| c.text.contains("preamble")).unwrap();
        assert_eq!(preamble.heading, "");
    }

    #[test]
    fn parse_markdown_idx_is_sequential() {
        let md = "# A\ntext\n# B\ntext\n# C\ntext\n";
        let chunks = parse_markdown("d", "f.md", md);
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(c.chunk_index, i);
        }
    }

    #[test]
    fn parse_markdown_heading_only_no_body_gives_no_chunk() {
        let md = "# Title\n";
        let chunks = parse_markdown("d", "f.md", md);
        assert!(chunks.is_empty());
    }

    // ── parse_csv ─────────────────────────────────────────────────────────────

    #[test]
    fn parse_csv_empty_content_gives_no_chunks() {
        assert!(parse_csv("d", "f.csv", "").is_empty());
    }

    #[test]
    fn parse_csv_header_only_gives_no_chunks() {
        assert!(parse_csv("d", "f.csv", "col1,col2").is_empty());
    }

    #[test]
    fn parse_csv_single_data_row_gives_one_chunk() {
        let csv = "col1,col2\nval1,val2";
        let chunks = parse_csv("d", "f.csv", csv);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].chunk_type, "table");
    }

    #[test]
    fn parse_csv_chunk_includes_header() {
        let csv = "col1,col2\nval1,val2";
        let chunks = parse_csv("d", "f.csv", csv);
        assert!(chunks[0].text.contains("col1,col2"));
        assert!(chunks[0].text.contains("val1,val2"));
    }

    #[test]
    fn parse_csv_21_rows_gives_two_chunks() {
        let header = "h";
        let rows: Vec<String> = (1..=21).map(|i| format!("row{}", i)).collect();
        let csv = format!("{}\n{}", header, rows.join("\n"));
        let chunks = parse_csv("d", "f.csv", &csv);
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn parse_csv_heading_shows_row_range() {
        let csv = "col\nrow1\nrow2";
        let chunks = parse_csv("d", "f.csv", csv);
        assert_eq!(chunks[0].heading, "rows 1-2");
    }

    #[test]
    fn parse_csv_second_chunk_heading_continues_range() {
        let header = "h";
        let rows: Vec<String> = (1..=21).map(|i| format!("row{}", i)).collect();
        let csv = format!("{}\n{}", header, rows.join("\n"));
        let chunks = parse_csv("d", "f.csv", &csv);
        assert_eq!(chunks[1].heading, "rows 21-21");
    }

    // ── parse_text ────────────────────────────────────────────────────────────

    #[test]
    fn parse_text_empty_gives_no_chunks() {
        assert!(parse_text("d", "f.txt", "").is_empty());
    }

    #[test]
    fn parse_text_single_paragraph() {
        let chunks = parse_text("d", "f.txt", "hello world");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "hello world");
        assert_eq!(chunks[0].chunk_type, "paragraph");
    }

    #[test]
    fn parse_text_two_paragraphs_separated_by_blank_line() {
        let chunks = parse_text("d", "f.txt", "para one\n\npara two");
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn parse_text_heading_is_always_empty() {
        let chunks = parse_text("d", "f.txt", "some text");
        assert_eq!(chunks[0].heading, "");
    }

    #[test]
    fn parse_text_blank_only_paragraphs_skipped() {
        let chunks = parse_text("d", "f.txt", "\n\n   \n\nactual");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, "actual");
    }

    #[test]
    fn parse_text_large_paragraph_split_into_windows() {
        let big = "x".repeat(3200);
        let chunks = parse_text("d", "f.txt", &big);
        assert_eq!(chunks.len(), 2);
        for c in &chunks {
            assert!(c.text.len() <= 1600);
        }
    }

    // ── parse_document (filesystem) ───────────────────────────────────────────

    fn write_tmp(name: &str, content: &str) -> String {
        // Per-process, per-call unique subdir so tests don't collide with
        // leftovers from earlier runs owned by a different user on the
        // self-hosted CI runner (the prior fixed-path version hit EACCES).
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("gng_dp_test_{}_{}", std::process::id(), seq));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn parse_document_markdown_dispatches_correctly() {
        let path = write_tmp("gng_dp_test.md", "# Title\ncontent\n");
        let (meta, chunks) = parse_document(&path, "/tmp").unwrap();
        assert_eq!(chunks[0].chunk_type, "section");
        assert_eq!(meta.chunk_count, chunks.len());
    }

    #[test]
    fn parse_document_csv_dispatches_correctly() {
        let path = write_tmp("gng_dp_test.csv", "col1,col2\nv1,v2");
        let (meta, chunks) = parse_document(&path, "/tmp").unwrap();
        assert_eq!(chunks[0].chunk_type, "table");
        assert_eq!(meta.chunk_count, 1);
    }

    #[test]
    fn parse_document_txt_dispatches_correctly() {
        let path = write_tmp("gng_dp_test.txt", "paragraph one\n\nparagraph two");
        let (meta, chunks) = parse_document(&path, "/tmp").unwrap();
        assert_eq!(chunks[0].chunk_type, "paragraph");
        assert_eq!(meta.chunk_count, 2);
    }

    #[test]
    fn parse_document_meta_title_is_filename() {
        let path = write_tmp("gng_dp_title_test.txt", "text");
        let (meta, _) = parse_document(&path, "/tmp").unwrap();
        assert_eq!(meta.title, "gng_dp_title_test.txt");
    }

    #[test]
    fn parse_document_missing_file_returns_err() {
        assert!(parse_document("/tmp/gng_does_not_exist_xyz.md", "/tmp").is_err());
    }
}
