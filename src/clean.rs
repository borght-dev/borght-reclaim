use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

use rayon::prelude::*;
use serde::Serialize;

use crate::activity::{describe_occupants, ProcessSnapshot};
use crate::git::{self, Safekeeping, StatusEntry};
use crate::plan::{Action, Candidate, Safety, Section, TRASH_MARKER};
use crate::territory;
use crate::winfs::{self, WidePath};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Outcome {
    Removed,
    Skipped(String),
    Failed(String),
}

#[derive(Clone, Debug, Serialize)]
pub struct TargetResult {
    pub path: PathBuf,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CleanReport {
    pub results: Vec<TargetResult>,
    pub free_bytes_before: u64,
    pub free_bytes_after: u64,
}

impl CleanReport {
    pub fn freed_bytes(&self) -> u64 {
        self.free_bytes_after.saturating_sub(self.free_bytes_before)
    }

    pub fn removed_count(&self) -> usize {
        self.results.iter().filter(|result| result.outcome == Outcome::Removed).count()
    }

    pub fn not_removed(&self) -> impl Iterator<Item = &TargetResult> {
        self.results.iter().filter(|result| result.outcome != Outcome::Removed)
    }
}

#[derive(Default)]
pub struct CleanProgress {
    pub history: Option<crate::history::Run>,
    pub finished_targets: AtomicUsize,
    pub removed_entries: AtomicUsize,
    pub total_targets: AtomicUsize,
    pub current: Mutex<String>,
    pub cancelled: AtomicBool,
}

pub fn clean(scan_root: &Path, candidates: &[Candidate], progress: &CleanProgress) -> CleanReport {
    let total_targets = candidates.iter().map(|candidate| candidate.targets.len()).sum();
    progress.total_targets.store(total_targets, Ordering::Relaxed);
    let free_bytes_before = winfs::volume_space(scan_root).map_or(0, |space| space.free_bytes);

    let cleaner = Cleaner {
        scan_root,
        progress,
        processes: ProcessSnapshot::capture(),
        trash_sequence: AtomicU32::new(0),
    };
    let results =
        candidates.iter().flat_map(|candidate| cleaner.clean_candidate(candidate)).collect();

    let free_bytes_after = winfs::volume_space(scan_root).map_or(0, |space| space.free_bytes);
    let report = CleanReport { results, free_bytes_before, free_bytes_after };
    if let Some(run) = &progress.history {
        run.finish(&report, progress.cancelled.load(Ordering::Relaxed));
    }
    report
}

struct Cleaner<'a> {
    scan_root: &'a Path,
    progress: &'a CleanProgress,
    processes: ProcessSnapshot,
    trash_sequence: AtomicU32,
}

impl Cleaner<'_> {
    fn clean_candidate(&self, candidate: &Candidate) -> Vec<TargetResult> {
        if let Some(refusal) = self.refusal(candidate) {
            return self.skip_all(candidate, &refusal);
        }
        match &candidate.action {
            Action::Unavailable => self.skip_all(candidate, &candidate.reason),
            Action::DeleteTrees | Action::DeleteFiles => {
                self.each_target(candidate, |path| self.remove(path))
            }
            Action::DeleteUnlinkedCacheEntries => {
                self.each_target(candidate, |path| self.remove_unlinked_cache_entry(path))
            }
            Action::EmptyRecycleBin => self.each_target(candidate, |_| {
                match winfs::empty_recycle_bin(&winfs::volume_root(self.scan_root)) {
                    Ok(()) => Outcome::Removed,
                    Err(error) => Outcome::Failed(error.to_string()),
                }
            }),
            Action::RemoveWorktree { repository, verified_head, .. } => self
                .each_target(candidate, |path| {
                    self.remove_worktree(repository, path, verified_head, None)
                }),
            Action::RemoveWorktreeWithChanges { repository, verified_head } => {
                let Some(details) = &candidate.worktree else {
                    return self
                        .skip_all(candidate, "the confirmed worktree is missing from the plan");
                };
                self.each_target(candidate, |path| {
                    self.remove_worktree(
                        repository,
                        path,
                        verified_head,
                        Some(&details.status_entries),
                    )
                })
            }
            Action::UninstallGlobalPackage { prefix, package } => {
                self.each_target(candidate, |_| uninstall_global_package(prefix, package))
            }
        }
    }

    fn refusal(&self, candidate: &Candidate) -> Option<String> {
        if self.progress.cancelled.load(Ordering::Relaxed) {
            return Some("cancelled".to_string());
        }
        let confirm_changes = matches!(candidate.action, Action::RemoveWorktreeWithChanges { .. });
        if confirm_changes || matches!(candidate.section, Section::NeedsLook(_)) {
            let is_confirmable = match &candidate.action {
                Action::RemoveWorktreeWithChanges { .. } => candidate
                    .worktree
                    .as_ref()
                    .is_some_and(|details| !details.status_entries.is_empty()),
                // A leftover worktree folder without git metadata: nothing to list file by file.
                Action::DeleteTrees => candidate.safety == Safety::Review,
                _ => false,
            };
            if !is_confirmable
                || !matches!(candidate.section, Section::NeedsLook(_))
                || !candidate.ticked
                || !matches!(candidate.targets.as_slice(), [target]
                    if candidate.occupancy_root.as_ref() == Some(&target.path))
            {
                return Some(format!("blocked: {}", candidate.reason));
            }
        } else if candidate.section == Section::InUse || candidate.safety == Safety::Blocked {
            return Some(format!("blocked: {}", candidate.reason));
        }
        let root = candidate.occupancy_root.clone()?;
        let current_processes = confirm_changes.then(ProcessSnapshot::capture);
        let processes = current_processes.as_ref().unwrap_or(&self.processes);
        let occupants = processes.occupants(&[root]).remove(0);
        (!occupants.is_empty())
            .then(|| format!("workspace now in use by {}", describe_occupants(&occupants)))
    }

    fn skip_all(&self, candidate: &Candidate, reason: &str) -> Vec<TargetResult> {
        self.each_target(candidate, |_| Outcome::Skipped(reason.to_string()))
    }

    fn each_target(
        &self,
        candidate: &Candidate,
        handle: impl Fn(&Path) -> Outcome,
    ) -> Vec<TargetResult> {
        candidate
            .targets
            .iter()
            .map(|target| {
                *self.progress.current.lock().unwrap() = target.path.display().to_string();
                let outcome = if self.progress.cancelled.load(Ordering::Relaxed) {
                    Outcome::Skipped("cancelled".to_string())
                } else {
                    handle(&target.path)
                };
                self.progress.finished_targets.fetch_add(1, Ordering::Relaxed);
                let result = TargetResult { path: target.path.clone(), outcome };
                if let Some(run) = &self.progress.history {
                    run.target(&result);
                }
                result
            })
            .collect()
    }

    fn remove(&self, path: &Path) -> Outcome {
        if let Err(refusal) = deletable_within(self.scan_root, path) {
            return Outcome::Skipped(refusal);
        }
        let wide = WidePath::new(path);
        let attributes = match winfs::attributes(&wide) {
            Ok(attributes) => attributes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Outcome::Skipped("already gone".to_string())
            }
            Err(error) => return Outcome::Failed(error.to_string()),
        };
        if !winfs::is_directory(attributes) {
            return match winfs::delete_file(&wide) {
                Ok(()) => {
                    self.progress.removed_entries.fetch_add(1, Ordering::Relaxed);
                    Outcome::Removed
                }
                Err(error) => Outcome::Skipped(format!("in use ({error})")),
            };
        }
        if winfs::is_link(attributes) {
            return match winfs::remove_directory(&wide) {
                Ok(()) => {
                    self.progress.removed_entries.fetch_add(1, Ordering::Relaxed);
                    Outcome::Removed
                }
                Err(error) => Outcome::Failed(error.to_string()),
            };
        }
        self.remove_directory_tree(path, &wide)
    }

    /// Renaming first proves nothing inside is open and takes the folder away from other
    /// tools in one atomic step; only then are its contents deleted.
    fn remove_directory_tree(&self, path: &Path, wide: &WidePath) -> Outcome {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let already_trash = name.contains(TRASH_MARKER);
        let trash_path = if already_trash {
            path.to_path_buf()
        } else {
            let sequence = self.trash_sequence.fetch_add(1, Ordering::Relaxed);
            path.with_file_name(format!("{name}{TRASH_MARKER}{}-{sequence}", std::process::id()))
        };
        let wide_trash = WidePath::new(&trash_path);
        if !already_trash {
            if let Err(error) = winfs::rename(wide, &wide_trash) {
                return Outcome::Skipped(format!("in use ({error})"));
            }
        }
        match delete_tree(&wide_trash, self.progress) {
            0 => Outcome::Removed,
            failures => Outcome::Failed(format!(
                "{failures} entries could not be deleted; the rest is left at {}",
                trash_path.display()
            )),
        }
    }

    fn remove_unlinked_cache_entry(&self, entry: &Path) -> Outcome {
        match linked_file_count(&WidePath::new(entry)) {
            Ok(0) => {}
            Ok(linked) => {
                return Outcome::Skipped(format!("{linked} files are linked into a project again"))
            }
            Err(error) => return Outcome::Failed(error.to_string()),
        }
        let outcome = self.remove(entry);
        if outcome == Outcome::Removed {
            remove_bun_version_junction(entry);
        }
        outcome
    }

    fn remove_worktree(
        &self,
        repository: &Path,
        worktree: &Path,
        verified_head: &str,
        accepted: Option<&[StatusEntry]>,
    ) -> Outcome {
        if let Err(refusal) = deletable_within(self.scan_root, worktree) {
            return Outcome::Skipped(refusal);
        }
        let lock = match git::lock_worktree(repository, worktree) {
            Ok(lock) => lock,
            Err(error) => {
                return Outcome::Skipped(format!("git could not reserve the worktree: {error}"))
            }
        };
        let state = match git::inspect_worktree(worktree) {
            Err(error) if accepted.is_some() => {
                return Outcome::Skipped(format!("could not recheck confirmed files: {error}"));
            }
            Err(error) => return Outcome::Failed(format!("git could not inspect it: {error}")),
            Ok(state) => state,
        };
        if let Some(accepted) = accepted {
            if state.head != verified_head {
                return Outcome::Skipped(format!(
                    "HEAD in {} moved after you confirmed",
                    worktree.display()
                ));
            }
            if let Some(path) = changed_status_path(accepted, &state.confirmed_entries()) {
                return Outcome::Skipped(format!("{} changed after you confirmed", path.display()));
            }
            if let Some(path) = &state.opaque_status_path {
                return Outcome::Skipped(format!(
                    "{} cannot be checked file by file",
                    path.display()
                ));
            }
            if let Some(work) = state.submodule_work {
                return Outcome::Skipped(format!("no longer removable: {work}"));
            }
            if state.safekeeping() == Safekeeping::Nowhere {
                return Outcome::Skipped(format!(
                    "HEAD in {} is no longer saved elsewhere",
                    worktree.display()
                ));
            }
        } else {
            if let Some(changes) = state.blocker() {
                return Outcome::Skipped(format!("no longer removable: {changes}"));
            }
            if state.head != verified_head {
                return Outcome::Skipped("it has new commits since the analysis".to_string());
            }
        }
        let contents = match std::fs::read_dir(worktree).and_then(|entries| {
            entries.map(|entry| entry.map(|entry| entry.path())).collect::<io::Result<Vec<_>>>()
        }) {
            Ok(contents) => contents,
            Err(error) => return Outcome::Failed(format!("could not list the worktree: {error}")),
        };
        // Keep the checkout registered and discoverable if any contents survive deletion.
        let failures: Vec<_> = contents
            .par_iter()
            .filter(|path| path.file_name().is_some_and(|name| !name.eq_ignore_ascii_case(".git")))
            .filter_map(|path| match self.remove(path) {
                Outcome::Removed => None,
                outcome => Some(format!("{}: {outcome:?}", path.display())),
            })
            .collect();
        if !failures.is_empty() {
            return Outcome::Failed(format!("worktree contents remain: {}", failures.join("; ")));
        }
        if let Err(error) = lock.release() {
            return Outcome::Failed(format!("could not release the worktree lock: {error}"));
        }
        // Tracked files have been removed by us after verification, so Git's final
        // clean check must be skipped. A single force still respects worktree locks.
        match git::remove_worktree(repository, worktree, true) {
            Ok(()) => Outcome::Removed,
            Err(error) => Outcome::Failed(format!("git worktree remove: {error}")),
        }
    }
}

/// Both snapshots are sorted by path and change kind in `git::inspect_worktree`.
fn changed_status_path<'a>(
    accepted: &'a [StatusEntry],
    current: &'a [StatusEntry],
) -> Option<&'a Path> {
    for (before, after) in accepted.iter().zip(current) {
        if before != after {
            return Some(before.path.as_path().min(after.path.as_path()));
        }
    }
    accepted
        .get(current.len())
        .or_else(|| current.get(accepted.len()))
        .map(|entry| entry.path.as_path())
}

fn uninstall_global_package(prefix: &Path, package: &str) -> Outcome {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let uninstalled = std::process::Command::new("cmd")
        .args(["/c", "npm", "uninstall", "--global", package, "--prefix"])
        .arg(prefix)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match uninstalled {
        Ok(output) if output.status.success() => Outcome::Removed,
        Ok(output) => Outcome::Failed(String::from_utf8_lossy(&output.stderr).trim().to_string()),
        Err(error) => Outcome::Failed(format!("could not start npm: {error}")),
    }
}

fn deletable_within(scan_root: &Path, path: &Path) -> Result<(), String> {
    let inside_scan = path.starts_with(scan_root) && path != scan_root;
    if !path.is_absolute() || !inside_scan || path.parent().is_none() {
        return Err(format!("refused: outside {}", scan_root.display()));
    }
    if path.components().any(|component| component.as_os_str() == ".git") {
        return Err("refused: git data is never deleted".to_string());
    }
    if territory::is_inside_installed_software(path) {
        return Err("refused: Windows and installed programs are never deleted".to_string());
    }
    Ok(())
}

enum Child {
    File(WidePath),
    Link(WidePath),
    Directory(WidePath),
}

fn list_children(directory: &WidePath) -> io::Result<Vec<Child>> {
    let mut children = Vec::new();
    winfs::read_directory(directory, |entry| {
        let path = directory.join(entry.name);
        children.push(match (entry.is_directory(), entry.is_link()) {
            (false, _) => Child::File(path),
            (true, true) => Child::Link(path),
            (true, false) => Child::Directory(path),
        });
    })?;
    Ok(children)
}

/// Deletes in parallel, never following junctions or symlinks. Returns how many entries survived.
fn delete_tree(directory: &WidePath, progress: &CleanProgress) -> u64 {
    let Ok(children) = list_children(directory) else {
        return 1;
    };
    let surviving: u64 = children
        .par_iter()
        .with_min_len(8)
        .map(|child| match child {
            Child::File(path) => count_deletion(winfs::delete_file(path), progress),
            Child::Link(path) => count_deletion(winfs::remove_directory(path), progress),
            Child::Directory(path) => delete_tree(path, progress),
        })
        .sum();
    surviving + count_deletion(winfs::remove_directory(directory), progress)
}

fn count_deletion(result: io::Result<()>, progress: &CleanProgress) -> u64 {
    if result.is_ok() {
        progress.removed_entries.fetch_add(1, Ordering::Relaxed);
        0
    } else {
        1
    }
}

fn linked_file_count(directory: &WidePath) -> io::Result<u64> {
    let mut linked = 0;
    for child in list_children(directory)? {
        linked += match child {
            Child::File(path) => u64::from(winfs::hard_link_count(&path)? > 1),
            Child::Link(_) => 0,
            Child::Directory(path) => linked_file_count(&path)?,
        };
    }
    Ok(linked)
}

/// Bun keeps `<cache>\<name>\<version>@@@1` as a junction to `<cache>\<name>@<version>@@@1`.
fn bun_version_junction(entry: &Path) -> Option<PathBuf> {
    let entry_name = entry.file_name()?.to_str()?;
    let marker = entry_name.find("@@@")?;
    let version_separator = entry_name[..marker].rfind('@').filter(|&position| position > 0)?;
    let (package, version) =
        (&entry_name[..version_separator], &entry_name[version_separator + 1..]);
    Some(entry.parent()?.join(package).join(version))
}

fn remove_bun_version_junction(entry: &Path) {
    let Some(junction) = bun_version_junction(entry) else {
        return;
    };
    let wide_junction = WidePath::new(&junction);
    if winfs::attributes(&wide_junction).is_ok_and(winfs::is_link) {
        let _ = winfs::remove_directory(&wide_junction);
    }
    if let Some(versions) = junction.parent() {
        let _ = winfs::remove_directory(&WidePath::new(versions));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{Kind, Target};
    use std::fs;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn make_junction(link: &Path, target: &Path) {
        let created = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(std::path::absolute(link).unwrap())
            .arg(std::path::absolute(target).unwrap())
            .output()
            .unwrap();
        assert!(created.status.success(), "{}", String::from_utf8_lossy(&created.stderr));
    }

    fn candidate(action: Action, paths: &[PathBuf]) -> Candidate {
        Candidate {
            kind: Kind::BuildOutput,
            safety: Safety::Safe,
            section: Section::Ready,
            ticked: true,
            worktree: None,
            title: String::new(),
            detail: String::new(),
            reason: String::new(),
            location: 0,
            size: 0,
            frees: 0,
            action,
            targets: paths
                .iter()
                .map(|path| Target { node: 0, path: path.clone(), frees: 0 })
                .collect(),
            occupancy_root: None,
        }
    }

    fn outcomes(root: &Path, candidate: Candidate) -> Vec<Outcome> {
        clean(root, &[candidate], &CleanProgress::default())
            .results
            .into_iter()
            .map(|result| result.outcome)
            .collect()
    }

    fn run_git(directory: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(directory)
            .args(["-c", "protocol.file.allow=always"])
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    fn worktree_fixture(root: &Path) -> (PathBuf, PathBuf, Candidate) {
        let repository = root.join("repo");
        fs::create_dir(&repository).unwrap();
        run_git(&repository, &["init", "--quiet", "--initial-branch=main"]);
        run_git(&repository, &["config", "core.fsmonitor", "false"]);
        write(&repository.join("src/readme.md"), "committed work");
        write(&repository.join(".gitignore"), "node_modules/\n");
        run_git(&repository, &["add", "."]);
        run_git(&repository, &["commit", "--quiet", "-m", "initial"]);
        let worktree = root.join("checkout");
        run_git(
            &repository,
            &["worktree", "add", "--quiet", "-b", "feature", worktree.to_str().unwrap()],
        );
        let head = git::inspect_worktree(&worktree).unwrap().head;
        let mut item = candidate(
            Action::RemoveWorktree {
                repository: repository.clone(),
                regenerable: Vec::new(),
                verified_head: head,
            },
            std::slice::from_ref(&worktree),
        );
        item.safety = Safety::Review;
        (repository, worktree, item)
    }

    fn confirmed_dirty_worktree(root: &Path) -> (PathBuf, PathBuf, Candidate) {
        let (repository, worktree, mut item) = worktree_fixture(root);
        write(&worktree.join("docs/plan.md"), "draft");
        let state = git::inspect_worktree(&worktree).unwrap();
        let status_entries = state.confirmed_entries();
        item.kind = Kind::Worktree;
        item.safety = Safety::Blocked;
        item.section = Section::NeedsLook(crate::plan::Stuck::StrayFiles);
        item.ticked = true;
        item.occupancy_root = Some(worktree.clone());
        item.worktree = Some(crate::plan::WorktreeDetails {
            branch: state.branch,
            proof: Some(crate::plan::Proof::InBranch("main".into())),
            idle_seconds: 7 * 24 * 3600,
            repository: "repo".into(),
            folder: "checkout".into(),
            ignored_local_files: state.ignored_local_files,
            status_entries,
            thread: None,
        });
        item.action = Action::RemoveWorktreeWithChanges {
            repository: repository.clone(),
            verified_head: state.head,
        };
        (repository, worktree, item)
    }

    #[test]
    fn dirty_worktree_requires_confirmation_and_unchanged_files() {
        let root = tempfile::tempdir().unwrap();
        let (repository, worktree, item) = confirmed_dirty_worktree(root.path());
        let mut unticked = item.clone();
        unticked.ticked = false;
        assert!(matches!(outcomes(root.path(), unticked)[0], Outcome::Skipped(_)));
        assert!(worktree.join("docs/plan.md").exists());
        assert_eq!(outcomes(root.path(), item), [Outcome::Removed]);
        assert!(!worktree.exists());
        assert!(repository.join("src/readme.md").exists());
        run_git(&repository, &["rev-parse", "--verify", "feature"]);
    }

    #[test]
    fn dirty_worktree_recheck_names_changed_new_vanished_files_and_head() {
        for (case, expected) in [
            ("size", r"docs\plan.md"),
            ("mtime", r"docs\plan.md"),
            ("new", r"docs\another.md"),
            ("vanished", r"docs\plan.md"),
            ("kind", r"docs\plan.md"),
            ("head", "HEAD in"),
            ("ignored", r"local\draft.md"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (repository, worktree, item) = confirmed_dirty_worktree(root.path());
            let plan = worktree.join("docs/plan.md");
            match case {
                "size" => {
                    let modified = fs::metadata(&plan).unwrap().modified().unwrap();
                    write(&plan, "larger draft");
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&plan)
                        .unwrap()
                        .set_modified(modified)
                        .unwrap();
                }
                "mtime" => {
                    let file = fs::OpenOptions::new().write(true).open(&plan).unwrap();
                    let modified = file.metadata().unwrap().modified().unwrap();
                    file.set_modified(modified + std::time::Duration::from_secs(60)).unwrap();
                }
                "new" => write(&worktree.join("docs/another.md"), "new"),
                "vanished" => fs::remove_file(plan).unwrap(),
                "kind" => run_git(&worktree, &["add", "docs/plan.md"]),
                "head" => run_git(&worktree, &["commit", "--allow-empty", "-m", "new HEAD"]),
                "ignored" => {
                    let exclude = repository.join(".git/info/exclude");
                    write(&exclude, "local/\n");
                    write(&worktree.join("local/draft.md"), "ignored after confirmation");
                }
                _ => unreachable!(),
            }
            let result = outcomes(root.path(), item);
            assert!(
                matches!(&result[0], Outcome::Skipped(reason) if reason.contains(expected)),
                "{case}: {result:?}"
            );
            assert!(worktree.join(".git").exists());
            run_git(&repository, &["worktree", "lock", worktree.to_str().unwrap()]);
            run_git(&repository, &["worktree", "unlock", worktree.to_str().unwrap()]);
        }
    }

    #[test]
    fn worktree_files_use_parallel_deletion_and_report_progress() {
        let root = tempfile::tempdir().unwrap();
        let (repository, worktree, item) = worktree_fixture(root.path());
        let progress = CleanProgress::default();
        let report = clean(root.path(), &[item], &progress);
        assert_eq!(report.results[0].outcome, Outcome::Removed);
        assert!(!worktree.exists());
        assert!(repository.join("src/readme.md").exists());
        assert!(
            progress.removed_entries.load(Ordering::Relaxed) > 0,
            "worktree contents must use the progress-reporting native deleter"
        );
        let listed = std::process::Command::new("git")
            .arg("-C")
            .arg(&repository)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        assert!(!String::from_utf8_lossy(&listed.stdout).contains("checkout"));
    }

    #[test]
    fn locked_or_dirty_worktrees_are_left_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (repository, worktree, item) = worktree_fixture(root.path());
        run_git(&repository, &["worktree", "lock", worktree.to_str().unwrap()]);
        let result = outcomes(root.path(), item.clone());
        assert!(!matches!(result[0], Outcome::Removed));
        assert!(worktree.join("src/readme.md").exists());
        run_git(&repository, &["worktree", "unlock", worktree.to_str().unwrap()]);
        write(&worktree.join("src/readme.md"), "uncommitted edits");
        assert!(matches!(outcomes(root.path(), item)[0], Outcome::Skipped(_)));
        assert_eq!(
            fs::read_to_string(worktree.join("src/readme.md")).unwrap(),
            "uncommitted edits"
        );
    }

    #[test]
    fn failed_worktree_deletion_keeps_registration_and_releases_our_lock() {
        let root = tempfile::tempdir().unwrap();
        let (repository, worktree, item) = worktree_fixture(root.path());
        let held = fs::File::open(worktree.join("src/readme.md")).unwrap();
        let result = outcomes(root.path(), item);
        assert!(matches!(result[0], Outcome::Failed(_)));
        assert!(worktree.join(".git").exists());
        assert_eq!(fs::read_to_string(worktree.join("src/readme.md")).unwrap(), "committed work");
        run_git(&repository, &["worktree", "lock", worktree.to_str().unwrap()]);
        run_git(&repository, &["worktree", "unlock", worktree.to_str().unwrap()]);
        drop(held);
    }

    #[test]
    fn worktree_with_new_commits_is_left_untouched() {
        let root = tempfile::tempdir().unwrap();
        let (_, worktree, item) = worktree_fixture(root.path());
        write(&worktree.join("new.md"), "new work");
        run_git(&worktree, &["add", "."]);
        run_git(&worktree, &["commit", "--quiet", "-m", "new work"]);
        assert!(matches!(outcomes(root.path(), item)[0], Outcome::Skipped(_)));
        assert_eq!(fs::read_to_string(worktree.join("new.md")).unwrap(), "new work");
    }

    #[test]
    fn parallel_worktree_deletion_preserves_junction_targets_and_other_branches() {
        let root = tempfile::tempdir().unwrap();
        let (repository, worktree, item) = worktree_fixture(root.path());
        let precious = root.path().join("precious");
        write(&precious.join("keep.md"), "keep");
        make_junction(&worktree.join("node_modules"), &precious);
        assert_eq!(outcomes(root.path(), item), [Outcome::Removed]);
        assert_eq!(fs::read_to_string(precious.join("keep.md")).unwrap(), "keep");
        run_git(&repository, &["rev-parse", "--verify", "feature"]);
    }

    #[test]
    fn native_worktree_cleanup_rechecks_submodule_work_and_removes_its_store() {
        let root = tempfile::tempdir().unwrap();
        let (repository, worktree, mut item) = worktree_fixture(root.path());
        let library = root.path().join("library");
        fs::create_dir(&library).unwrap();
        run_git(&library, &["init", "--quiet"]);
        run_git(&library, &["config", "core.fsmonitor", "false"]);
        write(&library.join("lib.md"), "library");
        run_git(&library, &["add", "."]);
        run_git(&library, &["commit", "--quiet", "-m", "library"]);
        run_git(
            &repository,
            &["submodule", "add", "--quiet", library.to_str().unwrap(), "vendor/lib"],
        );
        run_git(&repository, &["commit", "--quiet", "-am", "submodule"]);
        run_git(&worktree, &["merge", "--quiet", "--ff-only", "main"]);
        run_git(&worktree, &["submodule", "update", "--init", "--quiet"]);
        let state = git::inspect_worktree(&worktree).unwrap();
        assert!(state.has_submodules);
        let location = git::locate(&worktree).unwrap();
        if let Action::RemoveWorktree { verified_head, .. } = &mut item.action {
            *verified_head = state.head;
        }
        write(&worktree.join("vendor/lib/draft.md"), "unsaved work");
        assert!(matches!(outcomes(root.path(), item.clone())[0], Outcome::Skipped(_)));
        assert!(worktree.join("vendor/lib/draft.md").exists());
        fs::remove_file(worktree.join("vendor/lib/draft.md")).unwrap();
        assert_eq!(outcomes(root.path(), item), [Outcome::Removed]);
        assert!(!location.git_directory.exists());
        assert!(repository.join("vendor/lib/lib.md").exists());
    }

    #[test]
    fn removes_nested_trees_including_read_only_files() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("project/bin");
        write(&output.join("Debug/net9.0/app.dll"), "binary");
        write(&output.join("Debug/app.pdb"), "symbols");
        let read_only = output.join("Debug/locked.config");
        write(&read_only, "config");
        let mut permissions = fs::metadata(&read_only).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&read_only, permissions).unwrap();

        let result =
            outcomes(root.path(), candidate(Action::DeleteTrees, std::slice::from_ref(&output)));

        assert_eq!(result, vec![Outcome::Removed]);
        assert!(!output.exists());
        assert!(root.path().join("project").exists());
    }

    #[test]
    fn junction_inside_a_deleted_tree_keeps_its_target() {
        let root = tempfile::tempdir().unwrap();
        let precious = root.path().join("precious");
        write(&precious.join("thesis.docx"), "years of work");
        let dependencies = root.path().join("project/node_modules");
        write(&dependencies.join("left-pad/index.js"), "module.exports = 1");
        make_junction(&dependencies.join("linked-package"), &precious);

        let result = outcomes(
            root.path(),
            candidate(Action::DeleteTrees, std::slice::from_ref(&dependencies)),
        );

        assert_eq!(result, vec![Outcome::Removed]);
        assert!(!dependencies.exists());
        assert_eq!(fs::read_to_string(precious.join("thesis.docx")).unwrap(), "years of work");
    }

    #[test]
    fn tree_with_an_open_file_is_skipped_untouched() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("project/obj");
        write(&output.join("a.cache"), "a");
        write(&output.join("deep/b.cache"), "b");
        let held_open = fs::File::open(output.join("deep/b.cache")).unwrap();

        let result =
            outcomes(root.path(), candidate(Action::DeleteTrees, std::slice::from_ref(&output)));

        assert!(matches!(&result[0], Outcome::Skipped(reason) if reason.starts_with("in use")));
        assert!(output.join("a.cache").exists());
        assert!(output.join("deep/b.cache").exists());
        drop(held_open);
    }

    #[test]
    fn refuses_paths_outside_the_scan_root_and_git_data() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        write(&elsewhere.path().join("keep/file.txt"), "keep");
        write(&root.path().join("repo/.git/objects/pack/pack.idx"), "objects");
        let targets = [
            elsewhere.path().join("keep"),
            root.path().join("repo/.git/objects"),
            root.path().to_path_buf(),
        ];

        let result = outcomes(root.path(), candidate(Action::DeleteTrees, &targets));

        assert!(result.iter().all(|outcome| matches!(outcome, Outcome::Skipped(_))));
        assert!(elsewhere.path().join("keep/file.txt").exists());
        assert!(root.path().join("repo/.git/objects/pack/pack.idx").exists());
    }

    #[test]
    fn refuses_windows_and_installed_programs_even_inside_the_scan_root() {
        let drive = Path::new(r"C:\");
        for installed in
            [r"C:\Windows\Temp\old", r"C:\Program Files\cursor\resources\app\node_modules"]
        {
            assert!(deletable_within(drive, Path::new(installed)).is_err(), "{installed}");
        }
        assert!(deletable_within(drive, Path::new(r"C:\Users\someone\Dev\project\bin")).is_ok());
    }

    #[test]
    fn blocked_candidates_are_never_executed() {
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("project/bin");
        write(&output.join("app.dll"), "binary");
        let mut blocked = candidate(Action::DeleteTrees, std::slice::from_ref(&output));
        blocked.safety = Safety::Blocked;

        let result = outcomes(root.path(), blocked);

        assert!(matches!(&result[0], Outcome::Skipped(_)));
        assert!(output.join("app.dll").exists());
    }

    #[test]
    fn cache_entry_is_removed_with_its_junction_only_while_nothing_links_to_it() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let unlinked = cache.join("left-pad@1.3.0@@@1");
        let linked = cache.join("@scope").join("core@7.29.0@@@1");
        write(&unlinked.join("index.js"), "unlinked");
        write(&linked.join("lib/index.js"), "linked");
        fs::create_dir_all(cache.join("left-pad")).unwrap();
        make_junction(&cache.join("left-pad/1.3.0@@@1"), &unlinked);
        let installed = root.path().join("project/node_modules/@scope/core/lib/index.js");
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        fs::hard_link(linked.join("lib/index.js"), &installed).unwrap();

        let result = outcomes(
            root.path(),
            candidate(Action::DeleteUnlinkedCacheEntries, &[unlinked.clone(), linked.clone()]),
        );

        assert_eq!(result[0], Outcome::Removed);
        assert!(matches!(&result[1], Outcome::Skipped(_)));
        assert!(!unlinked.exists());
        assert!(!cache.join("left-pad").exists());
        assert!(linked.join("lib/index.js").exists());
    }

    #[test]
    fn bun_junction_path_splits_scoped_and_plain_names_at_the_version() {
        let plain = bun_version_junction(Path::new(r"D:\cache\accepts@2.0.0@@@1")).unwrap();
        let scoped = bun_version_junction(Path::new(r"D:\cache\@babel\core@7.29.0@@@1")).unwrap();

        assert_eq!(plain, Path::new(r"D:\cache\accepts\2.0.0@@@1"));
        assert_eq!(scoped, Path::new(r"D:\cache\@babel\core\7.29.0@@@1"));
    }
}
