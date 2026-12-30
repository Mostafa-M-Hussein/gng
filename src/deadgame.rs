use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    High,
    Medium,
    Low,
}

impl Severity {
    pub fn label(&self) -> &str {
        match self {
            Severity::Critical => "CRITICAL",
            Severity::High => "HIGH",
            Severity::Medium => "MEDIUM",
            Severity::Low => "LOW",
        }
    }
    pub fn icon(&self) -> &str {
        match self {
            Severity::Critical => "🔴",
            Severity::High => "🟠",
            Severity::Medium => "🟡",
            Severity::Low => "⚪",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    DeadCode,
    Hotspot,
    LargeFunction,
}

impl FindingKind {
    pub fn label(&self) -> &str {
        match self {
            FindingKind::DeadCode => "dead code",
            FindingKind::Hotspot => "hotspot",
            FindingKind::LargeFunction => "large function",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub id: usize,
    pub kind: FindingKind,
    pub symbol: String,
    pub file: String,
    pub detail: String,
    pub severity: Severity,
    pub dismissed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeadGame {
    pub findings: Vec<Finding>,
    pub next_id: usize,
    pub scanned_at: u64,
}

impl DeadGame {
    fn path(project_root: &Path) -> PathBuf {
        project_root.join(".gng").join("deadgame.json")
    }

    pub fn load(project_root: &Path) -> Self {
        let path = Self::path(project_root);
        let Ok(data) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&data).unwrap_or_default()
    }

    pub fn save(&self, project_root: &Path) {
        let path = Self::path(project_root);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(data) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(&path, data);
        }
    }

    pub fn needs_scan(&self) -> bool {
        if self.scanned_at == 0 {
            return true;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now.saturating_sub(self.scanned_at) > 86_400 // 24h
    }

    pub fn unreviewed(&self) -> Vec<&Finding> {
        self.findings.iter().filter(|f| !f.dismissed).collect()
    }

    pub fn add(
        &mut self,
        kind: FindingKind,
        symbol: String,
        file: String,
        detail: String,
        severity: Severity,
    ) {
        // Skip if already tracked (same kind + symbol)
        if self
            .findings
            .iter()
            .any(|f| f.kind == kind && f.symbol == symbol)
        {
            return;
        }
        self.next_id += 1;
        self.findings.push(Finding {
            id: self.next_id,
            kind,
            symbol,
            file,
            detail,
            severity,
            dismissed: false,
        });
    }

    pub fn dismiss(&mut self, id: usize) -> bool {
        if let Some(f) = self.findings.iter_mut().find(|f| f.id == id) {
            f.dismissed = true;
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        self.findings.clear();
        self.next_id = 0;
        self.scanned_at = 0;
    }

    /// Paginated show: returns findings sorted by severity, offset/limit applied.
    /// A limit of 0 means "no limit" (same as format()).
    pub fn format_paged(&self, offset: usize, limit: usize) -> String {
        let all: Vec<&Finding> = {
            let order = [
                Severity::Critical,
                Severity::High,
                Severity::Medium,
                Severity::Low,
            ];
            let mut sorted: Vec<&Finding> = self.findings.iter().filter(|f| !f.dismissed).collect();
            sorted.sort_by_key(|f| order.iter().position(|s| s == &f.severity).unwrap_or(99));
            sorted
        };
        let total = all.len();

        if total == 0 {
            return "DeadGame: no unreviewed findings. Run `code_deadgame(action=\"scan\")` to analyse.".to_string();
        }

        let effective_limit = if limit == 0 { total } else { limit };
        let page: Vec<&&Finding> = all.iter().skip(offset).take(effective_limit).collect();

        let mut out = format!(
            "## DeadGame Findings (showing {}-{} of {} unreviewed)\n\n",
            offset + 1,
            (offset + page.len()).min(total),
            total
        );

        for f in &page {
            let short_file = f.file.split('/').next_back().unwrap_or(&f.file);
            out.push_str(&format!(
                "{} [{}] **{}** ({}) — {} `{}`\n",
                f.severity.icon(),
                f.id,
                f.symbol,
                f.kind.label(),
                f.detail,
                short_file
            ));
        }

        let remaining = total.saturating_sub(offset + page.len());
        if remaining > 0 {
            out.push_str(&format!(
                "\n→ {} more — use offset={}, limit={} for next page.",
                remaining,
                offset + effective_limit,
                effective_limit
            ));
        }
        out
    }

    pub fn format(&self) -> String {
        if self.findings.is_empty() {
            return "DeadGame: no findings. Run `code_deadgame(action=\"scan\")` to analyse."
                .to_string();
        }

        let mut out = String::from("## DeadGame Findings\n\n");

        let mut by_severity = [
            (Severity::Critical, vec![]),
            (Severity::High, vec![]),
            (Severity::Medium, vec![]),
            (Severity::Low, vec![]),
        ];

        for f in &self.findings {
            let bucket = match f.severity {
                Severity::Critical => &mut by_severity[0].1,
                Severity::High => &mut by_severity[1].1,
                Severity::Medium => &mut by_severity[2].1,
                Severity::Low => &mut by_severity[3].1,
            };
            bucket.push(f);
        }

        for (sev, findings) in &by_severity {
            if findings.is_empty() {
                continue;
            }
            out.push_str(&format!("### {} {}\n", sev.icon(), sev.label()));
            for f in findings {
                let status = if f.dismissed { " ~~dismissed~~" } else { "" };
                let short_file = f.file.split('/').next_back().unwrap_or(&f.file);
                out.push_str(&format!(
                    "- [{}] **{}** ({}) — {} `{}`{}\n",
                    f.id,
                    f.symbol,
                    f.kind.label(),
                    f.detail,
                    short_file,
                    status
                ));
            }
            out.push('\n');
        }

        let total = self.findings.len();
        let dismissed = self.findings.iter().filter(|f| f.dismissed).count();
        let unreviewed = total - dismissed;
        out.push_str(&format!("{}/{} reviewed — use `code_deadgame(action=\"dismiss\", id=N)` to acknowledge findings.", dismissed, total));
        if unreviewed == 0 {
            out.push_str(" ✅ All clear!");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_finding(dg: &mut DeadGame, kind: FindingKind, symbol: &str, sev: Severity) {
        dg.add(
            kind,
            symbol.to_string(),
            "file.rs".to_string(),
            "detail".to_string(),
            sev,
        );
    }

    #[test]
    fn add_deduplicates_same_kind_and_symbol() {
        let mut dg = DeadGame::default();
        make_finding(&mut dg, FindingKind::DeadCode, "foo", Severity::Low);
        make_finding(&mut dg, FindingKind::DeadCode, "foo", Severity::High);
        assert_eq!(dg.findings.len(), 1);
    }

    #[test]
    fn add_allows_same_symbol_different_kind() {
        let mut dg = DeadGame::default();
        make_finding(&mut dg, FindingKind::DeadCode, "foo", Severity::Low);
        make_finding(&mut dg, FindingKind::Hotspot, "foo", Severity::Low);
        make_finding(&mut dg, FindingKind::LargeFunction, "foo", Severity::Low);
        assert_eq!(dg.findings.len(), 3);
    }

    #[test]
    fn add_increments_next_id() {
        let mut dg = DeadGame::default();
        make_finding(&mut dg, FindingKind::DeadCode, "a", Severity::Low);
        make_finding(&mut dg, FindingKind::DeadCode, "b", Severity::Low);
        assert_eq!(dg.findings[0].id, 1);
        assert_eq!(dg.findings[1].id, 2);
    }

    #[test]
    fn dismiss_returns_true_for_existing_id() {
        let mut dg = DeadGame::default();
        make_finding(&mut dg, FindingKind::DeadCode, "x", Severity::Medium);
        let id = dg.findings[0].id;
        assert!(dg.dismiss(id));
        assert!(dg.findings[0].dismissed);
    }

    #[test]
    fn dismiss_returns_false_for_missing_id() {
        let mut dg = DeadGame::default();
        assert!(!dg.dismiss(999));
    }

    #[test]
    fn unreviewed_excludes_dismissed() {
        let mut dg = DeadGame::default();
        make_finding(&mut dg, FindingKind::DeadCode, "a", Severity::Low);
        make_finding(&mut dg, FindingKind::DeadCode, "b", Severity::Low);
        dg.dismiss(dg.findings[0].id);
        assert_eq!(dg.unreviewed().len(), 1);
    }

    #[test]
    fn clear_resets_all_state() {
        let mut dg = DeadGame::default();
        make_finding(&mut dg, FindingKind::DeadCode, "a", Severity::Critical);
        dg.scanned_at = 12345;
        dg.clear();
        assert!(dg.findings.is_empty());
        assert_eq!(dg.next_id, 0);
        assert_eq!(dg.scanned_at, 0);
    }

    #[test]
    fn needs_scan_true_when_never_scanned() {
        let dg = DeadGame::default();
        assert!(dg.needs_scan());
    }

    #[test]
    fn needs_scan_false_when_recently_scanned() {
        let mut dg = DeadGame::default();
        dg.scanned_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(!dg.needs_scan());
    }

    #[test]
    fn format_paged_empty_returns_scan_prompt() {
        let dg = DeadGame::default();
        let out = dg.format_paged(0, 10);
        assert!(out.contains("scan"));
    }

    #[test]
    fn format_paged_respects_offset_and_limit() {
        let mut dg = DeadGame::default();
        for i in 0..5u8 {
            make_finding(
                &mut dg,
                FindingKind::DeadCode,
                &format!("fn_{}", i),
                Severity::Low,
            );
        }
        let page = dg.format_paged(2, 2);
        assert!(page.contains("showing 3-4 of 5"));
    }

    #[test]
    fn format_paged_zero_limit_means_no_limit() {
        let mut dg = DeadGame::default();
        for i in 0..10u8 {
            make_finding(
                &mut dg,
                FindingKind::DeadCode,
                &format!("fn_{}", i),
                Severity::Low,
            );
        }
        let page = dg.format_paged(0, 0);
        assert!(page.contains("showing 1-10 of 10"));
        assert!(!page.contains("more"));
    }

    #[test]
    fn format_paged_shows_next_page_hint() {
        let mut dg = DeadGame::default();
        for i in 0..5u8 {
            make_finding(
                &mut dg,
                FindingKind::DeadCode,
                &format!("fn_{}", i),
                Severity::Low,
            );
        }
        let page = dg.format_paged(0, 2);
        assert!(page.contains("more"));
        assert!(page.contains("offset=2"));
    }

    #[test]
    fn format_paged_sorts_by_severity() {
        let mut dg = DeadGame::default();
        make_finding(&mut dg, FindingKind::DeadCode, "low_fn", Severity::Low);
        make_finding(
            &mut dg,
            FindingKind::DeadCode,
            "critical_fn",
            Severity::Critical,
        );
        make_finding(&mut dg, FindingKind::DeadCode, "high_fn", Severity::High);
        let page = dg.format_paged(0, 10);
        let crit_pos = page.find("critical_fn").unwrap_or(usize::MAX);
        let high_pos = page.find("high_fn").unwrap_or(usize::MAX);
        let low_pos = page.find("low_fn").unwrap_or(usize::MAX);
        assert!(crit_pos < high_pos && high_pos < low_pos);
    }

    #[test]
    fn severity_labels_and_icons() {
        assert_eq!(Severity::Critical.label(), "CRITICAL");
        assert_eq!(Severity::High.label(), "HIGH");
        assert_eq!(Severity::Medium.label(), "MEDIUM");
        assert_eq!(Severity::Low.label(), "LOW");
        assert!(!Severity::Critical.icon().is_empty());
    }

    #[test]
    fn finding_kind_labels() {
        assert_eq!(FindingKind::DeadCode.label(), "dead code");
        assert_eq!(FindingKind::Hotspot.label(), "hotspot");
        assert_eq!(FindingKind::LargeFunction.label(), "large function");
    }
}
