use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use crate::git::StatusEntry;
use crate::plan::{Action, Candidate, KeptGroup, Kind, Plan, Section, Stuck};
use crate::scan::{NodeId, Tree};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Keep,
    Remove,
    BuildOutput,
}

impl Pick {
    pub fn label(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Remove => "remove",
            Self::BuildOutput => "build_output",
        }
    }

    fn default_for(candidate: &Candidate) -> Self {
        if candidate.ticked {
            Self::Remove
        } else {
            Self::Keep
        }
    }
}

type CandidateKey = (PathBuf, Kind);

struct RememberedPick {
    pick: Pick,
    section: Section,
    // Approving a worktree only approves the head and file list the user saw.
    // None is also the approval for a leftover folder with no git metadata.
    approval: Option<(String, Vec<StatusEntry>)>,
}

fn approval(candidate: &Candidate) -> Option<(&str, &[StatusEntry])> {
    match (&candidate.action, &candidate.worktree) {
        (Action::RemoveWorktreeWithChanges { verified_head, .. }, Some(details)) => {
            Some((verified_head, &details.status_entries))
        }
        _ => None,
    }
}

impl RememberedPick {
    fn new(candidate: &Candidate, pick: Pick) -> Self {
        let approval = if pick == Pick::Remove {
            approval(candidate).map(|(head, entries)| (head.to_owned(), entries.to_vec()))
        } else {
            None
        };
        Self { pick, section: candidate.section, approval }
    }

    fn for_candidate(&self, candidate: &Candidate) -> Option<Pick> {
        if self.pick == Pick::Remove && matches!(candidate.section, Section::NeedsLook(_)) {
            let accepted =
                self.approval.as_ref().map(|(head, entries)| (head.as_str(), entries.as_slice()));
            return (self.section == candidate.section && accepted == approval(candidate))
                .then_some(self.pick);
        }
        // A prior approval of unsaved files cannot select a different kind of removal.
        (self.pick == Pick::Keep || !matches!(self.section, Section::NeedsLook(_)))
            .then_some(self.pick)
    }
}

#[derive(Default)]
pub(super) struct BuildOutput {
    pub indices: Vec<usize>,
    pub bytes: u64,
}

#[derive(Default)]
pub(super) struct Rows {
    keys: Vec<CandidateKey>,
    pub worktrees: Vec<usize>,
    pub other_ready: Vec<usize>,
    pub stuck: BTreeMap<Stuck, Vec<usize>>,
    pub in_use: Vec<(NodeId, usize)>,
    pub kept: BTreeMap<KeptGroup, Vec<usize>>,
    pub build: HashMap<usize, BuildOutput>,
    pub folded: Vec<Option<usize>>,
    interactive: Vec<bool>,
}

impl Rows {
    fn new(tree: &Tree, plan: &Plan) -> Self {
        let mut rows = Self::default();
        let mut in_use = HashSet::new();
        for (index, candidate) in plan.candidates.iter().enumerate() {
            rows.keys.push((tree.path(candidate.location), candidate.kind));
            let folded = plan.folded_into_worktree(tree, index);
            let visible = folded.is_none();
            rows.folded.push(folded);
            rows.interactive.push(
                visible
                    && candidate.section != Section::InUse
                    && !matches!(candidate.action, Action::Unavailable),
            );
            if !visible {
                continue;
            }
            match candidate.section {
                Section::Ready if candidate.worktree.is_some() => {
                    rows.worktrees.push(index);
                    let (indices, bytes) = plan.worktree_build_output(tree, index);
                    rows.build.insert(index, BuildOutput { indices, bytes });
                }
                Section::Ready => rows.other_ready.push(index),
                Section::NeedsLook(kind) => rows.stuck.entry(kind).or_default().push(index),
                Section::InUse if in_use.insert(candidate.location) => {
                    rows.in_use.push((candidate.location, index));
                }
                Section::InUse => {}
                Section::UsuallyKept(kind) => rows.kept.entry(kind).or_default().push(index),
            }
        }
        rows.in_use.sort_by_key(|&(node, _)| std::cmp::Reverse(tree.node(node).size));
        rows
    }
}

#[derive(Default)]
pub(super) struct Selection {
    remembered: HashMap<CandidateKey, RememberedPick>,
    picks: Vec<Pick>,
    pub rows: Rows,
}

impl Selection {
    pub fn adopt(&mut self, tree: &Tree, plan: &Plan, complete: bool) {
        self.rows = Rows::new(tree, plan);
        if complete {
            let current: HashMap<_, _> = self.rows.keys.iter().zip(&plan.candidates).collect();
            // The quick plan omits worktrees. Only prune once the thorough plan has arrived.
            self.remembered.retain(|key, pick| {
                current.get(key).is_some_and(|candidate| {
                    candidate.section != Section::InUse && pick.for_candidate(candidate).is_some()
                })
            });
        }
        self.picks = plan
            .candidates
            .iter()
            .enumerate()
            .map(|(index, candidate)| {
                if !self.rows.interactive[index] {
                    return Pick::Keep;
                }
                let pick = self
                    .remembered
                    .get(&self.rows.keys[index])
                    .and_then(|remembered| remembered.for_candidate(candidate))
                    .unwrap_or_else(|| Pick::default_for(candidate));
                if pick == Pick::BuildOutput
                    && self.rows.build.get(&index).is_none_or(|build| build.bytes == 0)
                {
                    Pick::Keep
                } else {
                    pick
                }
            })
            .collect();
    }

    pub fn clear_current(&mut self) {
        self.rows = Rows::default();
        self.picks.clear();
    }

    pub fn pick(&self, index: usize) -> Pick {
        self.picks[index]
    }

    pub fn selected(&self) -> Vec<bool> {
        let mut selected: Vec<_> = self.picks.iter().map(|&pick| pick == Pick::Remove).collect();
        for (&index, build) in &self.rows.build {
            if self.picks[index] == Pick::BuildOutput {
                for &child in &build.indices {
                    selected[child] = true;
                }
            }
        }
        selected
    }

    pub fn selected_rows(&self) -> usize {
        self.picks.iter().filter(|&&pick| pick != Pick::Keep).count()
    }

    pub fn set(&mut self, plan: &Plan, index: usize, pick: Pick) -> bool {
        if self.picks[index] == pick || !self.rows.interactive[index] {
            return false;
        }
        let candidate = &plan.candidates[index];
        self.remembered.insert(self.rows.keys[index].clone(), RememberedPick::new(candidate, pick));
        self.picks[index] = pick;
        true
    }

    pub fn reset(&mut self, plan: &Plan, defaults: bool) -> Vec<(usize, Pick)> {
        self.remembered.clear();
        let mut changes = Vec::new();
        for (index, candidate) in plan.candidates.iter().enumerate() {
            if !self.rows.interactive[index] {
                continue;
            }
            let pick = if defaults { Pick::default_for(candidate) } else { Pick::Keep };
            if self.picks[index] != pick {
                self.picks[index] = pick;
                changes.push((index, pick));
            }
            if !defaults {
                self.remembered
                    .insert(self.rows.keys[index].clone(), RememberedPick::new(candidate, pick));
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::manual_candidate;
    use crate::plan::{Safety, WorktreeDetails};
    use crate::scan::{scan, ScanProgress};

    #[test]
    fn worktree_choice_keeps_its_path_through_the_quick_plan_and_reordering() {
        let root = tempfile::tempdir().unwrap();
        for folder in ["one", "two"] {
            std::fs::create_dir_all(root.path().join(folder).join("build")).unwrap();
            std::fs::write(root.path().join(folder).join("build/output"), b"build").unwrap();
        }
        let tree = scan(root.path(), &ScanProgress::default()).unwrap();
        let worktree = |folder: &str| {
            let node = tree.find(&root.path().join(folder)).unwrap();
            let mut candidate = manual_candidate(&tree, node);
            candidate.kind = Kind::Worktree;
            candidate.ticked = true;
            candidate.title = "same branch name".into();
            candidate.worktree = Some(WorktreeDetails {
                branch: Some(candidate.title.clone()),
                proof: None,
                idle_seconds: 90000,
                repository: "repo".into(),
                folder: folder.into(),
                ignored_local_files: Vec::new(),
                status_entries: Vec::new(),
                thread: None,
            });
            candidate
        };
        let node = tree.find(&root.path().join("one/build")).unwrap();
        let mut output = manual_candidate(&tree, node);
        output.kind = Kind::BuildOutput;
        output.safety = Safety::Safe;
        output.ticked = true;
        let plan = Plan { candidates: vec![worktree("one"), worktree("two"), output.clone()] };
        let mut selection = Selection::default();
        selection.adopt(&tree, &plan, true);
        assert_eq!(selection.selected(), [true, true, false]);
        assert!(selection.set(&plan, 0, Pick::BuildOutput));
        assert!(selection.set(&plan, 1, Pick::Keep));
        assert_eq!(selection.selected(), [false, false, true]);
        assert_eq!(selection.selected_rows(), 1);

        selection.clear_current();
        selection.adopt(&tree, &Plan { candidates: vec![output.clone()] }, false);
        let mut renamed = worktree("one");
        renamed.title = "renamed in the list".into();
        let refreshed = Plan { candidates: vec![output, worktree("two"), renamed] };
        selection.adopt(&tree, &refreshed, true);
        assert_eq!(selection.selected(), [true, false, false]);
        assert_eq!(selection.selected_rows(), 1);
    }
}
