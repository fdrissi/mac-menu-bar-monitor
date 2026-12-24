//! What the panel shows, with no AppKit in sight, so the rules can be tested.

use crate::procs::Group;
use crate::scan::{Folder, Tree};
use crate::sys::Metrics;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

pub const ROWS: usize = 8;
pub const HISTORY: usize = 60;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tab {
    Cpu,
    Memory,
    Disk,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DiskView {
    Storage,
    Activity,
}

pub enum Scan {
    Idle,
    Running,
    Done(Arc<Tree>),
}

#[derive(Clone, PartialEq, Debug)]
pub enum Action {
    Tab(Tab),
    Disk(DiskView),
    Ask(String),
    Cancel,
    Quit,
    Force,
    Scan,
    Open(PathBuf),
    Back,
    Reveal(PathBuf),
    Menu,
}

pub struct State {
    pub tab: Tab,
    pub disk_view: DiskView,
    pub metrics: Metrics,
    pub history: VecDeque<f64>,
    pub groups: Vec<Group>,
    /// Keys of the visible rows, in order.
    pub shown: Vec<String>,
    /// Captured when the user clicked ✕: later samples cannot change what gets ended.
    pub confirm: Option<Group>,
    /// The pointer is over the list, so rows must not move under it.
    pub hold: bool,
    pub scan: Scan,
    /// Folders entered in the storage list, and the rows of the current one.
    pub trail: Vec<PathBuf>,
    pub folders: Vec<Folder>,
    pub notice: Option<(String, Instant)>,
}

impl State {
    pub fn new() -> Self {
        State {
            tab: Tab::Cpu,
            disk_view: DiskView::Storage,
            metrics: Metrics::default(),
            history: VecDeque::with_capacity(HISTORY),
            groups: vec![],
            shown: vec![],
            confirm: None,
            hold: false,
            scan: Scan::Idle,
            trail: vec![],
            folders: vec![],
            notice: None,
        }
    }

    pub fn metrics(&mut self, m: Metrics) {
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back(m.cpu);
        self.metrics = m;
    }

    pub fn groups(&mut self, g: Vec<Group>) {
        self.groups = g;
        if let Some(c) = &self.confirm {
            let alive = self.groups.iter().any(|g| g.key == c.key && g.ids.contains(&c.main));
            if !alive {
                self.confirm = None;
            }
        }
        self.arrange(self.hold || self.confirm.is_some());
    }

    pub fn value(&self, g: &Group) -> f64 {
        match self.tab {
            Tab::Cpu => g.cpu,
            Tab::Memory => g.mem as f64,
            Tab::Disk => g.disk,
        }
    }

    /// Ranks rows by the current tab. With `keep`, rows on screen stay where they are; only
    /// ended ones leave, and new ones fill in at the bottom.
    pub fn arrange(&mut self, keep: bool) {
        // Idle processes say nothing about disk activity; everything else always has a rank.
        let busy = |g: &&Group| self.tab != Tab::Disk || g.disk >= 1000.0;
        let mut ranked: Vec<&Group> = self.groups.iter().collect();
        ranked.sort_by(|a, b| {
            self.value(b).total_cmp(&self.value(a)).then(b.mem.cmp(&a.mem)).then(a.key.cmp(&b.key))
        });
        let mut shown = Vec::with_capacity(ROWS);
        if keep {
            shown.extend(self.shown.iter().filter(|k| ranked.iter().any(|g| g.key == **k)).cloned());
        }
        for g in ranked.into_iter().filter(busy) {
            if shown.len() >= ROWS {
                break;
            }
            if !shown.contains(&g.key) {
                shown.push(g.key.clone());
            }
        }
        self.shown = shown;
    }

    pub fn rows(&self) -> Vec<&Group> {
        self.shown.iter().filter_map(|k| self.groups.iter().find(|g| g.key == *k)).collect()
    }

    pub fn scanned(&mut self, t: Tree) {
        self.scan = Scan::Done(Arc::new(t));
        self.browse();
    }

    fn browse(&mut self) {
        let Scan::Done(t) = &self.scan else { return };
        self.folders = t.list(self.trail.last().map(PathBuf::as_path));
        // The folder on screen may have been deleted since.
        if self.folders.is_empty() && self.trail.pop().is_some() {
            self.browse();
        }
    }

    /// Handles everything that only touches state; returns false if the app must act.
    pub fn apply(&mut self, a: &Action) -> bool {
        match a {
            Action::Tab(t) => {
                self.tab = *t;
                self.confirm = None;
                self.arrange(false);
            }
            Action::Disk(v) => {
                self.disk_view = *v;
                self.confirm = None;
                self.arrange(false);
            }
            Action::Ask(key) => {
                self.confirm = self.groups.iter().find(|g| g.key == *key && !g.protected).cloned();
            }
            Action::Cancel => self.confirm = None,
            Action::Open(p) => {
                self.trail.push(p.clone());
                self.browse();
            }
            Action::Back => {
                self.trail.pop();
                self.browse();
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procs::Ident;

    fn g(pid: i32, cpu: f64) -> Group {
        let id = Ident { pid, start: (1, 0) };
        Group {
            key: pid.to_string(),
            name: String::new(),
            app: None,
            ids: vec![id],
            main: id,
            cpu,
            mem: 0,
            disk: 0.0,
            protected: pid == 99,
        }
    }

    #[test]
    fn rows_hold_still_under_the_pointer() {
        let mut s = State::new();
        s.groups(vec![g(1, 10.0), g(2, 5.0)]);
        assert_eq!(s.shown, ["1", "2"]);
        s.hold = true;
        s.groups(vec![g(1, 1.0), g(2, 5.0), g(3, 90.0)]);
        assert_eq!(s.shown, ["1", "2", "3"]);
        s.hold = false;
        s.groups(vec![g(1, 1.0), g(2, 5.0), g(3, 90.0)]);
        assert_eq!(s.shown, ["3", "2", "1"]);
    }

    #[test]
    fn confirmation_is_dropped_when_its_target_exits_or_context_changes() {
        let mut s = State::new();
        s.groups(vec![g(1, 1.0), g(99, 1.0)]);
        s.apply(&Action::Ask("99".into()));
        assert!(s.confirm.is_none(), "protected");
        s.apply(&Action::Ask("1".into()));
        assert!(s.confirm.is_some());
        s.groups(vec![g(2, 1.0)]);
        assert!(s.confirm.is_none(), "exited");
        s.apply(&Action::Ask("2".into()));
        s.apply(&Action::Tab(Tab::Memory));
        assert!(s.confirm.is_none(), "tab changed");
    }
}
