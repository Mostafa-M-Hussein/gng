use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgendaItem {
    pub id: usize,
    pub text: String,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Agenda {
    pub items: Vec<AgendaItem>,
    pub next_id: usize,
}

impl Agenda {
    fn path(project_root: &Path) -> PathBuf {
        project_root.join(".gng").join("agenda.json")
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

    pub fn pending(&self) -> Vec<&AgendaItem> {
        self.items.iter().filter(|i| !i.done).collect()
    }

    pub fn set_items(&mut self, texts: Vec<String>) {
        self.items.clear();
        self.next_id = 0;
        for text in texts {
            self.next_id += 1;
            self.items.push(AgendaItem {
                id: self.next_id,
                text,
                done: false,
            });
        }
    }

    pub fn add_item(&mut self, text: String) -> usize {
        self.next_id += 1;
        let id = self.next_id;
        self.items.push(AgendaItem {
            id,
            text,
            done: false,
        });
        id
    }

    pub fn mark_done(&mut self, id: usize) -> bool {
        if let Some(item) = self.items.iter_mut().find(|i| i.id == id) {
            item.done = true;
            true
        } else {
            false
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.next_id = 0;
    }

    pub fn format(&self) -> String {
        if self.items.is_empty() {
            return "Agenda is empty.".to_string();
        }
        let mut out = String::from("## Agenda\n\n");
        for item in &self.items {
            let mark = if item.done { "✓" } else { "○" };
            out.push_str(&format!("{} [{}] {}\n", mark, item.id, item.text));
        }
        let done_count = self.items.iter().filter(|i| i.done).count();
        out.push_str(&format!("\n{}/{} complete", done_count, self.items.len()));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cg_agenda_{}_{}", name, std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    // ── core logic ──────────────────────────────────────────────────────────

    #[test]
    fn empty_by_default() {
        let a = Agenda::default();
        assert!(a.items.is_empty());
        assert_eq!(a.pending().len(), 0);
        assert_eq!(a.format(), "Agenda is empty.");
    }

    #[test]
    fn set_replaces_list() {
        let mut a = Agenda::default();
        a.set_items(vec!["p1".into(), "p2".into(), "p3".into()]);
        assert_eq!(a.items.len(), 3);
        assert_eq!(a.items[0].id, 1);
        assert_eq!(a.items[2].id, 3);
        // set again — IDs restart from 1
        a.set_items(vec!["x".into()]);
        assert_eq!(a.items.len(), 1);
        assert_eq!(a.items[0].id, 1);
    }

    #[test]
    fn add_appends_and_ids_increment() {
        let mut a = Agenda::default();
        let id1 = a.add_item("task A".into());
        let id2 = a.add_item("task B".into());
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(a.items.len(), 2);
    }

    #[test]
    fn mark_done_returns_true_for_valid_id() {
        let mut a = Agenda::default();
        a.set_items(vec!["p1".into(), "p2".into(), "p3".into()]);
        assert!(a.mark_done(2));
        assert!(a.items[1].done); // item 2 is done
        assert!(a.items[1].done);
        assert!(!a.items[0].done);
        assert!(!a.items[2].done);
    }

    #[test]
    fn mark_done_returns_false_for_missing_id() {
        let mut a = Agenda::default();
        a.set_items(vec!["p1".into()]);
        assert!(!a.mark_done(99));
    }

    #[test]
    fn pending_excludes_done_items() {
        let mut a = Agenda::default();
        a.set_items(vec![
            "p1".into(),
            "p2".into(),
            "p3".into(),
            "p4".into(),
            "p5".into(),
        ]);
        a.mark_done(1);
        a.mark_done(3);
        // p2, p4, p5 pending — p5 is the "forgotten" one
        let pending = a.pending();
        assert_eq!(pending.len(), 3);
        let ids: Vec<usize> = pending.iter().map(|i| i.id).collect();
        assert!(ids.contains(&2));
        assert!(ids.contains(&4));
        assert!(ids.contains(&5)); // must surface even if skipped
    }

    #[test]
    fn clear_wipes_everything() {
        let mut a = Agenda::default();
        a.set_items(vec!["x".into(), "y".into()]);
        a.mark_done(1);
        a.clear();
        assert!(a.items.is_empty());
        assert_eq!(a.next_id, 0);
        assert_eq!(a.format(), "Agenda is empty.");
    }

    #[test]
    fn format_shows_correct_counts() {
        let mut a = Agenda::default();
        a.set_items(vec!["p1".into(), "p2".into(), "p3".into()]);
        a.mark_done(1);
        a.mark_done(3);
        let fmt = a.format();
        assert!(fmt.contains("✓ [1]"));
        assert!(fmt.contains("○ [2]"));
        assert!(fmt.contains("✓ [3]"));
        assert!(fmt.contains("2/3 complete"));
    }

    #[test]
    fn all_done_shows_complete() {
        let mut a = Agenda::default();
        a.set_items(vec!["p1".into(), "p2".into()]);
        a.mark_done(1);
        a.mark_done(2);
        assert_eq!(a.pending().len(), 0);
        assert!(a.format().contains("2/2 complete"));
    }

    // ── persistence ──────────────────────────────────────────────────────────

    #[test]
    fn save_and_load_roundtrip() {
        let dir = tmp_dir("roundtrip");
        let mut a = Agenda::default();
        a.set_items(vec![
            "fix auth".into(),
            "update docs".into(),
            "deploy".into(),
        ]);
        a.mark_done(2);
        a.save(&dir);

        let loaded = Agenda::load(&dir);
        assert_eq!(loaded.items.len(), 3);
        assert!(!loaded.items[0].done);
        assert!(loaded.items[1].done);
        assert!(!loaded.items[2].done);
        assert_eq!(loaded.next_id, 3);
        cleanup(&dir);
    }

    #[test]
    fn load_missing_file_returns_default() {
        let dir = std::env::temp_dir().join("cg_agenda_no_such_dir_xyzzy");
        let a = Agenda::load(&dir);
        assert!(a.items.is_empty());
    }

    #[test]
    fn load_corrupt_file_returns_default() {
        let dir = tmp_dir("corrupt");
        let cg_dir = dir.join(".gng");
        fs::create_dir_all(&cg_dir).unwrap();
        fs::write(cg_dir.join("agenda.json"), b"not json {{{{").unwrap();
        let a = Agenda::load(&dir);
        assert!(a.items.is_empty());
        cleanup(&dir);
    }

    #[test]
    fn ids_survive_after_partial_done_and_reload() {
        let dir = tmp_dir("partial");
        let mut a = Agenda::default();
        a.set_items(vec![
            "p1".into(),
            "p2".into(),
            "p3".into(),
            "p4".into(),
            "p5".into(),
        ]);
        a.mark_done(1);
        a.mark_done(2);
        a.mark_done(4);
        a.save(&dir);

        // Simulate: user forgot p3 and p5
        let loaded = Agenda::load(&dir);
        let pending: Vec<usize> = loaded.pending().iter().map(|i| i.id).collect();
        assert_eq!(pending, vec![3, 5]); // order preserved
        cleanup(&dir);
    }

    #[test]
    fn add_after_set_keeps_incrementing() {
        let mut a = Agenda::default();
        a.set_items(vec!["p1".into(), "p2".into()]);
        let id = a.add_item("p3".into());
        assert_eq!(id, 3);
        assert_eq!(a.items.len(), 3);
    }
}
