use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::activity::{describe_occupants, AgentSessions, Occupant, ProcessSnapshot};
use crate::format;
use crate::git::{
    self, Change, MergedPullRequests, Safekeeping, StatusEntry, WorkspaceLink, WorktreeState,
};
use crate::scan::{NodeId, Tree, ROOT};
use crate::t3;
use crate::territory::{self, Territory};

pub const TRASH_MARKER: &str = ".reclaim-trash-";
const SECONDS_PER_MINUTE: i64 = 60;
const SECONDS_PER_HOUR: i64 = 3600;
const SECONDS_PER_DAY: i64 = 24 * SECONDS_PER_HOUR;
const BYTES_PER_MEGABYTE: u64 = 1024 * 1024;
const CACHE_ENTRY_SETTLE_SECONDS: i64 = SECONDS_PER_DAY;
const BUN_ENTRY_MARKER: &str = "@@@";
const LARGE_FILES_SHOWN: usize = 40;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub root: PathBuf,
    pub scratch_directories: Vec<String>,
    pub scratch_max_age_days: i64,
    /// A workspace touched more recently than this is active: nothing in it is offered.
    pub active_within_minutes: i64,
    /// Build output of a workspace idle at least this long is removed without asking.
    pub build_output_idle_hours: i64,
    pub dependencies_idle_days: i64,
    pub npx_max_age_days: i64,
    /// A clean, pushed worktree is offered for removal after this long without activity.
    pub worktree_idle_days: i64,
    pub stale_folder_days: i64,
    pub stale_folder_megabytes: u64,
    pub large_file_megabytes: u64,
    pub minimum_candidate_megabytes: u64,
    pub protected_paths: Vec<PathBuf>,
    pub stop_offering: Vec<KeptGroup>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root: system_drive(),
            scratch_directories: vec!["tmp".into(), "temp".into()],
            scratch_max_age_days: 7,
            active_within_minutes: 30,
            build_output_idle_hours: 6,
            dependencies_idle_days: 7,
            npx_max_age_days: 14,
            worktree_idle_days: 7,
            stale_folder_days: 60,
            stale_folder_megabytes: 100,
            large_file_megabytes: 256,
            minimum_candidate_megabytes: 10,
            protected_paths: Vec::new(),
            stop_offering: Vec::new(),
        }
    }
}

fn system_drive() -> PathBuf {
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
    PathBuf::from(format!("{drive}\\"))
}

impl Config {
    pub fn file_path() -> Option<PathBuf> {
        Some(PathBuf::from(std::env::var_os("USERPROFILE")?).join(".reclaim.json"))
    }

    pub fn load() -> Result<Self, String> {
        let Some(path) = Self::file_path().filter(|path| path.exists()) else {
            return Ok(Self::default());
        };
        let json = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
        serde_json::from_str(&json).map_err(|error| format!("{}: {error}", path.display()))
    }

    pub fn stop_offering(group: KeptGroup) -> Result<(), String> {
        let path = Self::file_path().ok_or("USERPROFILE is missing")?;
        stop_offering_at(&path, group).map_err(|error| format!("{}: {error}", path.display()))
    }

    fn is_protected(&self, path: &Path) -> bool {
        self.protected_paths.iter().any(|protected| path.starts_with(protected))
    }
}

fn stop_offering_at(path: &Path, group: KeptGroup) -> std::io::Result<()> {
    static CONFIG_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = CONFIG_WRITE.lock().unwrap();
    let mut object: serde_json::Map<String, serde_json::Value> = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(error) => return Err(error),
    };
    let groups = object
        .entry("stop_offering")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| std::io::Error::other("stop_offering must be a JSON array"))?;
    let value = serde_json::to_value(group)?;
    if !groups.contains(&value) {
        groups.push(value);
        let json = serde_json::to_vec_pretty(&object)?;
        let pending = path.with_extension(format!("{}.writing", std::process::id()));
        let result = (|| {
            let mut file = std::fs::File::create(&pending)?;
            file.write_all(&json)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&pending, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&pending);
        }
        result?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Kind {
    BuildOutput,
    Dependencies,
    PackageCache,
    Scratch,
    RecycleBin,
    Worktree,
    GlobalPackage,
    StaleFolder,
    LargeFile,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::BuildOutput => "Build output",
            Kind::Dependencies => "Dependencies",
            Kind::PackageCache => "Package caches",
            Kind::Scratch => "Scratch files",
            Kind::RecycleBin => "Recycle bin",
            Kind::Worktree => "Finished worktrees",
            Kind::GlobalPackage => "Global CLI packages",
            Kind::StaleFolder => "Stale folders",
            Kind::LargeFile => "Large files",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Safety {
    /// Regenerable and provably unused: selected by default.
    Safe,
    /// Removable, but the trade-off is yours to judge.
    Review,
    /// Belongs to work that is active or not saved elsewhere.
    Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptGroup {
    YoungDependencies,
    GlobalCliPackages,
    LargeFiles,
    StaleFolders,
    NpmDownloadCache,
    UnprovenBuildOutput,
}

impl KeptGroup {
    pub(crate) fn for_candidate(kind: Kind, safety: Safety, reason: &str) -> Option<Self> {
        match (kind, safety) {
            (Kind::Dependencies, Safety::Review) => Some(Self::YoungDependencies),
            (Kind::GlobalPackage, Safety::Review) => Some(Self::GlobalCliPackages),
            (Kind::LargeFile, Safety::Review) => Some(Self::LargeFiles),
            (Kind::StaleFolder, _) => Some(Self::StaleFolders),
            (Kind::PackageCache, Safety::Review) if reason.contains("re-downloaded on demand") => {
                Some(Self::NpmDownloadCache)
            }
            (Kind::BuildOutput, Safety::Review) if reason.contains("not a git checkout") => {
                Some(Self::UnprovenBuildOutput)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stuck {
    HalfRemoved,
    StrayFiles,
    UnsavedWork,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Ready,
    NeedsLook(Stuck),
    InUse,
    UsuallyKept(KeptGroup),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Proof {
    MergedPullRequest(u64),
    Pushed,
    InBranch(String),
    OwnBranchOnly,
}

impl From<Safekeeping> for Option<Proof> {
    fn from(value: Safekeeping) -> Self {
        match value {
            Safekeeping::MergedPullRequest(number) => Some(Proof::MergedPullRequest(number)),
            Safekeeping::Pushed => Some(Proof::Pushed),
            Safekeeping::OtherLocalBranch(branch) => Some(Proof::InBranch(branch)),
            Safekeeping::OwnBranchOnly => Some(Proof::OwnBranchOnly),
            Safekeeping::Nowhere => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct WorktreeDetails {
    pub branch: Option<String>,
    pub proof: Option<Proof>,
    pub idle_seconds: i64,
    pub repository: String,
    pub folder: PathBuf,
    pub ignored_local_files: Vec<String>,
    /// Ephemeral confirmation data. A half-removed checkout can have tens of thousands of entries.
    #[serde(skip)]
    pub status_entries: Vec<StatusEntry>,
    /// The T3 Code thread that worked in this worktree, when T3 Code made it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<t3::Thread>,
}

#[derive(Clone, Debug, Serialize)]
pub enum Action {
    Unavailable,
    DeleteTrees,
    DeleteFiles,
    /// Rechecks at delete time that no project hardlinks into the entry any more.
    DeleteUnlinkedCacheEntries,
    EmptyRecycleBin,
    /// `verified_head` is the commit proven saved; a worktree that has moved on is left alone.
    RemoveWorktree {
        repository: PathBuf,
        regenerable: Vec<PathBuf>,
        verified_head: String,
    },
    /// The accepted entries are stored in the candidate's worktree details.
    RemoveWorktreeWithChanges {
        repository: PathBuf,
        verified_head: String,
    },
    UninstallGlobalPackage {
        prefix: PathBuf,
        package: String,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct Target {
    pub node: NodeId,
    pub path: PathBuf,
    pub frees: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Candidate {
    pub kind: Kind,
    pub safety: Safety,
    pub section: Section,
    pub ticked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeDetails>,
    pub title: String,
    pub detail: String,
    pub reason: String,
    pub location: NodeId,
    pub size: u64,
    pub frees: u64,
    pub action: Action,
    pub targets: Vec<Target>,
    /// Re-inspected for running processes right before anything is deleted.
    pub occupancy_root: Option<PathBuf>,
}

#[derive(Default, Serialize)]
pub struct Plan {
    pub candidates: Vec<Candidate>,
}

impl Plan {
    pub fn frees(&self, safety: Safety) -> u64 {
        self.candidates
            .iter()
            .filter(|candidate| candidate.safety == safety)
            .map(|candidate| candidate.frees)
            .sum()
    }

    /// Sums what the chosen candidates free, counting a target inside another chosen target once.
    pub fn frees_together(&self, tree: &Tree, chosen: impl Fn(usize) -> bool) -> u64 {
        let targets: HashMap<NodeId, u64> = self
            .candidates
            .iter()
            .enumerate()
            .filter(|(index, _)| chosen(*index))
            .flat_map(|(_, candidate)| &candidate.targets)
            .map(|target| (target.node, target.frees))
            .collect();
        let chosen_nodes: HashSet<NodeId> = targets.keys().copied().collect();
        targets
            .into_iter()
            .filter(|(node, _)| !has_ancestor_in(tree, *node, &chosen_nodes))
            .map(|(_, frees)| frees)
            .sum()
    }

    /// Keep the underlying candidates available for CLI cleanup and the worktree's build-only choice.
    pub fn folded_into_worktree(&self, tree: &Tree, index: usize) -> Option<usize> {
        let candidate = &self.candidates[index];
        if !matches!(candidate.kind, Kind::BuildOutput | Kind::Dependencies) {
            return None;
        }
        self.candidates.iter().position(|worktree| {
            worktree.kind == Kind::Worktree
                && worktree.section == Section::Ready
                && tree.is_inside(candidate.location, worktree.location)
        })
    }

    pub fn worktree_build_output(&self, tree: &Tree, worktree_index: usize) -> (Vec<usize>, u64) {
        let indices: Vec<_> = (0..self.candidates.len())
            .filter(|&index| {
                self.candidates[index].safety != Safety::Blocked
                    && self.folded_into_worktree(tree, index) == Some(worktree_index)
            })
            .collect();
        let bytes = self.frees_together(tree, |index| indices.binary_search(&index).is_ok());
        (indices, bytes)
    }
}

fn has_ancestor_in(tree: &Tree, node: NodeId, nodes: &HashSet<NodeId>) -> bool {
    let mut current = node;
    while current != ROOT {
        current = tree.node(current).parent;
        if nodes.contains(&current) {
            return true;
        }
    }
    false
}

pub struct Environment<'a> {
    pub processes: &'a ProcessSnapshot,
    pub sessions: &'a AgentSessions,
    pub now_unix: i64,
    pub depth: Depth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    /// Everything that needs no `git status`: ready in seconds.
    Quick,
    /// Also whole worktrees and repositories, each verified through git and merged pull requests.
    Thorough,
}

/// Judges idleness as of the scan, so a plan made from an older snapshot never counts the
/// time since then as idle time; processes, git and agent sessions are read live.
pub fn analyze(tree: &Tree, config: &Config, depth: Depth) -> Plan {
    let processes = ProcessSnapshot::capture();
    let sessions = AgentSessions::discover();
    let environment = Environment {
        processes: &processes,
        sessions: &sessions,
        now_unix: tree.stats.finished_unix,
        depth,
    };
    build_plan(tree, config, &environment)
}

pub fn build_plan(tree: &Tree, config: &Config, environment: &Environment) -> Plan {
    let mut discovery = Discovery::new(tree, config);
    discovery.run();
    let Discovery {
        mut workspaces,
        scratch_directories,
        package_caches,
        global_package_prefixes,
        recycle_bin,
        large_files,
        leftover_trash,
        ..
    } = discovery;

    keep_only_proven_build_output(tree, &mut workspaces);
    let activities = workspace_activities(tree, &workspaces, environment);
    let builder = Builder { tree, config, environment };

    let mut candidates = Vec::new();
    for (workspace, activity) in workspaces.iter().zip(&activities) {
        if workspace.is_ours_to_clean() {
            candidates.extend(builder.generated_candidates(workspace, activity));
        }
    }
    candidates.extend(builder.worktree_candidates(&workspaces, &activities));
    candidates.extend(builder.stale_folder_candidates(&workspaces, &scratch_directories));
    for &scratch in &scratch_directories {
        candidates.extend(builder.scratch_candidates(scratch));
    }
    for &cache in &package_caches {
        candidates.extend(builder.package_cache_candidates(cache));
    }
    for &prefix in &global_package_prefixes {
        candidates.extend(builder.global_package_candidates(prefix));
    }
    candidates.extend(recycle_bin.and_then(|bin| builder.recycle_bin_candidate(bin)));
    candidates.extend(builder.leftover_trash_candidate(&leftover_trash));
    candidates.extend(builder.large_file_candidates(large_files));

    let minimum_bytes = config.minimum_candidate_megabytes * BYTES_PER_MEGABYTE;
    candidates.retain(|candidate| {
        candidate.size.max(candidate.frees) >= minimum_bytes
            && !matches!(candidate.section, Section::UsuallyKept(group) if config.stop_offering.contains(&group))
    });
    candidates.sort_by_key(|candidate| (candidate.safety, std::cmp::Reverse(candidate.frees)));
    Plan { candidates }
}

struct Generated {
    node: NodeId,
    kind: Kind,
    label: &'static str,
    needs_ignore_proof: bool,
}

struct Workspace {
    root: NodeId,
    path: PathBuf,
    link: Option<WorkspaceLink>,
    git_directory: Option<PathBuf>,
    newest_source_unix: i64,
    generated: Vec<Generated>,
    is_worktree_slot: bool,
    contains_workspaces: bool,
    territory: Territory,
}

impl Workspace {
    /// Inside a program's own folder only worktree checkouts are someone's project; anything
    /// else there is the program itself.
    fn is_ours_to_clean(&self) -> bool {
        self.territory == Territory::Projects
            || self.is_worktree_slot
            || matches!(self.link, Some(WorkspaceLink::LinkedWorktree { .. }))
    }
}

#[derive(Default)]
struct Markers {
    has_git: bool,
    dotnet_project: bool,
    package_json: bool,
    cargo_toml: bool,
    is_project_root: bool,
    is_package_cache: bool,
    /// `npm install -g` target: packages in `node_modules` with npm's launcher pairs
    /// (`tool.cmd` + `tool.ps1`) beside it. Its packages are installed tools, not project
    /// dependencies, even when someone left a `package.json` there.
    is_global_package_prefix: bool,
}

impl Markers {
    fn read(tree: &Tree, directory: NodeId) -> Self {
        let mut markers = Markers::default();
        let mut bun_entries = 0;
        let mut has_node_modules = false;
        let mut command_launchers = HashSet::new();
        let mut powershell_launchers = HashSet::new();
        for child in tree.children(directory) {
            let name = tree.name(child);
            if tree.is_directory(child) {
                markers.has_git |= name == ".git";
                markers.is_package_cache |= name == "_cacache";
                has_node_modules |= name == "node_modules";
                bun_entries += usize::from(name.contains(BUN_ENTRY_MARKER));
                continue;
            }
            let lowercase = name.to_ascii_lowercase();
            if let Some(tool) = lowercase.strip_suffix(".cmd") {
                command_launchers.insert(tool.to_string());
            } else if let Some(tool) = lowercase.strip_suffix(".ps1") {
                powershell_launchers.insert(tool.to_string());
            }
            markers.has_git |= lowercase == ".git";
            markers.package_json |= lowercase == "package.json";
            markers.cargo_toml |= lowercase == "cargo.toml";
            let is_dotnet_project =
                [".csproj", ".fsproj", ".vbproj"].iter().any(|suffix| lowercase.ends_with(suffix));
            markers.dotnet_project |= is_dotnet_project;
            markers.is_project_root |= is_dotnet_project
                || matches!(lowercase.as_str(), "pyproject.toml" | "go.mod" | ".gitignore")
                || lowercase.ends_with(".sln")
                || lowercase.ends_with(".slnx");
        }
        markers.is_project_root |= markers.package_json || markers.cargo_toml;
        markers.is_package_cache |= bun_entries >= 3;
        markers.is_global_package_prefix =
            has_node_modules && !command_launchers.is_disjoint(&powershell_launchers);
        markers
    }
}

fn generated_rule(tree: &Tree, directory: NodeId, markers: &Markers) -> Option<Generated> {
    let name = tree.name(directory).to_ascii_lowercase();
    let build = |label| Some((Kind::BuildOutput, label, false));
    let rule = match name.as_str() {
        "node_modules" if markers.package_json && !markers.is_global_package_prefix => {
            Some((Kind::Dependencies, "node_modules", false))
        }
        artifacts if artifacts.starts_with(".artifacts") && markers.is_project_root => {
            Some((Kind::BuildOutput, "build artifacts", true))
        }
        "bin" | "obj" if markers.dotnet_project => build(".NET bin/obj"),
        "target" if markers.cargo_toml => build("cargo target"),
        ".next" | ".nuxt" | ".turbo" | ".angular" | ".svelte-kit" | ".parcel-cache"
        | "storybook-static"
            if markers.package_json =>
        {
            build("JS build cache")
        }
        "__pycache__" | ".pytest_cache" | ".mypy_cache" | ".ruff_cache" => build("Python cache"),
        "testresults" if markers.is_project_root => build("test results"),
        "playwright-report" | "test-results" if markers.package_json => build("test results"),
        "dist" | "out" | "build" if markers.package_json => {
            Some((Kind::BuildOutput, "JS build output", true))
        }
        ".venv" | "venv" if tree.child_named(directory, "pyvenv.cfg").is_some() => {
            Some((Kind::Dependencies, "Python venv", false))
        }
        _ => None,
    };
    rule.map(|(kind, label, needs_ignore_proof)| Generated {
        node: directory,
        kind,
        label,
        needs_ignore_proof,
    })
}

struct Discovery<'a> {
    tree: &'a Tree,
    config: &'a Config,
    workspaces: Vec<Workspace>,
    scratch_directories: Vec<NodeId>,
    package_caches: Vec<NodeId>,
    global_package_prefixes: Vec<NodeId>,
    recycle_bin: Option<NodeId>,
    large_files: Vec<NodeId>,
    leftover_trash: Vec<NodeId>,
    root_depth_below_drive: usize,
}

struct Visit {
    directory: NodeId,
    workspace: Option<usize>,
    /// Folders up to this many levels below a `worktrees` folder count as worktree checkouts,
    /// which covers both `worktrees\<branch>` and `worktrees\<repository>\<branch>`.
    worktree_slot_levels: u8,
    territory: Territory,
    depth_below_root: usize,
}

const WORKTREE_SLOT_LEVELS: u8 = 2;
const PAGING_FILES: [&str; 3] = ["pagefile.sys", "hiberfil.sys", "swapfile.sys"];

impl<'a> Discovery<'a> {
    fn new(tree: &'a Tree, config: &'a Config) -> Self {
        Self {
            tree,
            config,
            workspaces: Vec::new(),
            scratch_directories: Vec::new(),
            package_caches: Vec::new(),
            global_package_prefixes: Vec::new(),
            recycle_bin: None,
            large_files: Vec::new(),
            leftover_trash: Vec::new(),
            root_depth_below_drive: territory::depth_below_drive(tree.root_path()),
        }
    }

    fn run(&mut self) {
        let mut pending = vec![Visit {
            directory: ROOT,
            workspace: None,
            worktree_slot_levels: 0,
            territory: Territory::Projects,
            depth_below_root: 0,
        }];
        while let Some(visit) = pending.pop() {
            self.visit(visit, &mut pending);
        }
    }

    fn visit(&mut self, visit: Visit, pending: &mut Vec<Visit>) {
        let tree = self.tree;
        let directory = visit.directory;
        let markers = Markers::read(tree, directory);
        if markers.is_package_cache {
            self.package_caches.push(directory);
            return;
        }
        if markers.is_global_package_prefix {
            self.global_package_prefixes.push(directory);
        }

        let mut generated: Vec<Generated> = tree
            .children(directory)
            .filter(|&child| tree.is_directory(child) && !tree.is_link(child))
            .filter_map(|child| generated_rule(tree, child, &markers))
            .collect();
        let generated_nodes: HashSet<NodeId> = generated.iter().map(|item| item.node).collect();

        let is_worktree_slot = visit.worktree_slot_levels > 0 && markers.is_project_root;
        let opens_workspace = markers.has_git
            || is_worktree_slot
            || (visit.workspace.is_none() && !generated.is_empty());
        let workspace = if opens_workspace {
            self.open_workspace(directory, visit.workspace, is_worktree_slot, visit.territory)
        } else {
            visit.workspace
        };
        let slot_levels_below =
            if opens_workspace { 0 } else { visit.worktree_slot_levels.saturating_sub(1) };
        if let Some(index) = workspace {
            self.workspaces[index].generated.append(&mut generated);
        }

        let large_file_bytes = self.config.large_file_megabytes * BYTES_PER_MEGABYTE;
        for child in tree.children(directory) {
            let node = tree.node(child);
            if !tree.is_directory(child) {
                if let Some(index) = workspace {
                    let newest = &mut self.workspaces[index].newest_source_unix;
                    *newest = (*newest).max(node.modified_unix);
                }
                let is_paging_file = directory == ROOT
                    && PAGING_FILES
                        .iter()
                        .any(|paging| paging.eq_ignore_ascii_case(tree.name(child)));
                if node.frees >= large_file_bytes && !is_paging_file {
                    self.large_files.push(child);
                }
                continue;
            }
            let name = tree.name(child);
            let never_entered = matches!(name, ".git" | "node_modules");
            if tree.is_link(child) || never_entered || generated_nodes.contains(&child) {
                continue;
            }
            if name.contains(TRASH_MARKER) {
                self.leftover_trash.push(child);
                continue;
            }
            if directory == ROOT && self.claims_top_level_directory(child, name) {
                continue;
            }
            if !self.config.protected_paths.is_empty()
                && self.config.is_protected(&tree.path(child))
            {
                continue;
            }
            let territory = self.territory_of(child, &visit);
            if territory == Territory::InstalledSoftware {
                continue;
            }
            let holds_worktrees = matches!(name, ".worktrees" | "worktrees");
            pending.push(Visit {
                directory: child,
                workspace,
                worktree_slot_levels: if holds_worktrees {
                    WORKTREE_SLOT_LEVELS
                } else {
                    slot_levels_below
                },
                territory,
                depth_below_root: visit.depth_below_root + 1,
            });
        }
    }

    /// A territory starts at a folder met during the walk; pointing the scan at a folder
    /// inside one treats that folder as project space.
    fn territory_of(&self, child: NodeId, parent: &Visit) -> Territory {
        let child_depth_below_drive = self.root_depth_below_drive + parent.depth_below_root + 1;
        let may_start_territory = parent.territory == Territory::Projects
            && child_depth_below_drive <= territory::DEEPEST_START;
        if may_start_territory {
            Territory::starting_at(&self.tree.path(child))
        } else {
            parent.territory
        }
    }

    fn claims_top_level_directory(&mut self, directory: NodeId, name: &str) -> bool {
        if name.eq_ignore_ascii_case("$RECYCLE.BIN") {
            self.recycle_bin = Some(directory);
            return true;
        }
        if self.config.scratch_directories.iter().any(|scratch| scratch.eq_ignore_ascii_case(name))
        {
            self.scratch_directories.push(directory);
            return true;
        }
        name.eq_ignore_ascii_case("System Volume Information")
    }

    fn open_workspace(
        &mut self,
        root: NodeId,
        enclosing: Option<usize>,
        is_worktree_slot: bool,
        territory: Territory,
    ) -> Option<usize> {
        let path = self.tree.path(root);
        let location = git::locate(&path);
        if matches!(&location, Some(found) if found.link == WorkspaceLink::Submodule) {
            return enclosing;
        }
        if let Some(enclosing) = enclosing {
            self.workspaces[enclosing].contains_workspaces = true;
        }
        let (link, git_directory) = match location {
            Some(found) => (Some(found.link), Some(found.git_directory)),
            None => (None, None),
        };
        self.workspaces.push(Workspace {
            root,
            path,
            link,
            git_directory,
            newest_source_unix: 0,
            generated: Vec::new(),
            is_worktree_slot,
            contains_workspaces: false,
            territory,
        });
        Some(self.workspaces.len() - 1)
    }
}

/// `dist`, `out` and `build` are only build output when git ignores them and tracks nothing inside.
fn keep_only_proven_build_output(tree: &Tree, workspaces: &mut [Workspace]) {
    workspaces.par_iter_mut().for_each(|workspace| {
        let unproven: Vec<PathBuf> = workspace
            .generated
            .iter()
            .filter(|generated| generated.needs_ignore_proof)
            .map(|generated| tree.path(generated.node))
            .collect();
        if unproven.is_empty() || workspace.link.is_none() {
            return;
        }
        let proven = git::ignored_untracked(&workspace.path, &unproven);
        let mut unproven_paths = unproven.into_iter();
        workspace.generated.retain_mut(|generated| {
            if !generated.needs_ignore_proof {
                return true;
            }
            let path = unproven_paths.next().unwrap();
            generated.needs_ignore_proof = false;
            proven.contains(&path)
        });
    });
}

struct WorkspaceActivity {
    occupants: Vec<Occupant>,
    last_activity_unix: i64,
    last_activity_kind: &'static str,
}

fn workspace_activities(
    tree: &Tree,
    workspaces: &[Workspace],
    environment: &Environment,
) -> Vec<WorkspaceActivity> {
    let roots: Vec<PathBuf> = workspaces.iter().map(|workspace| workspace.path.clone()).collect();
    let occupants = environment.processes.occupants(&roots);
    workspaces
        .iter()
        .zip(occupants)
        .map(|(workspace, occupants)| {
            let newest_generated = workspace
                .generated
                .iter()
                .map(|generated| tree.node(generated.node).modified_unix)
                .max();
            let git_activity = workspace.git_directory.as_deref().and_then(git::last_activity_unix);
            let agent_activity = environment.sessions.last_activity_unix(&workspace.path);
            let (last_activity_unix, last_activity_kind) = [
                (Some(workspace.newest_source_unix), "source edit"),
                (newest_generated, "build or install"),
                (git_activity, "git commit or checkout"),
                (agent_activity, "agent session"),
            ]
            .into_iter()
            .filter_map(|(when, kind)| Some((when?, kind)))
            .max_by_key(|&(when, _)| when)
            .unwrap();
            WorkspaceActivity { occupants, last_activity_unix, last_activity_kind }
        })
        .collect()
}

struct Builder<'a> {
    tree: &'a Tree,
    config: &'a Config,
    environment: &'a Environment<'a>,
}

impl Builder<'_> {
    fn display_path(&self, node: NodeId) -> String {
        let path = self.tree.path(node);
        match path.strip_prefix(self.tree.root_path()) {
            Ok(relative) if !relative.as_os_str().is_empty() => relative.display().to_string(),
            _ => path.display().to_string(),
        }
    }

    fn target(&self, node: NodeId) -> Target {
        Target { node, path: self.tree.path(node), frees: self.tree.node(node).frees }
    }

    fn idle_seconds(&self, last_activity_unix: i64) -> i64 {
        (self.environment.now_unix - last_activity_unix).max(0)
    }

    fn age_seconds(&self, node: NodeId) -> i64 {
        self.idle_seconds(self.tree.node(node).modified_unix)
    }

    fn active_reason(&self, activity: &WorkspaceActivity) -> Option<String> {
        if !activity.occupants.is_empty() {
            let occupants = describe_occupants(&activity.occupants);
            return Some(format!("workspace in use by {occupants}"));
        }
        let idle = self.idle_seconds(activity.last_activity_unix);
        (idle < self.config.active_within_minutes * SECONDS_PER_MINUTE).then(|| {
            format!(
                "workspace active: last {} {} ago",
                activity.last_activity_kind,
                format::age(idle)
            )
        })
    }

    fn generated_safety(
        &self,
        kind: Kind,
        workspace: &Workspace,
        activity: &WorkspaceActivity,
    ) -> (Safety, String) {
        if let Some(reason) = self.active_reason(activity) {
            return (Safety::Blocked, reason);
        }
        let idle = self.idle_seconds(activity.last_activity_unix);
        let last = format!("last {} {} ago", activity.last_activity_kind, format::age(idle));
        let (threshold, threshold_text) = match kind {
            Kind::Dependencies => (
                self.config.dependencies_idle_days * SECONDS_PER_DAY,
                format!("{}d", self.config.dependencies_idle_days),
            ),
            _ => (
                self.config.build_output_idle_hours * SECONDS_PER_HOUR,
                format!("{}h", self.config.build_output_idle_hours),
            ),
        };
        if idle < threshold {
            let reason = format!(
                "no running process, but {last} (under {threshold_text}); needs a rebuild if work resumes"
            );
            return (Safety::Review, reason);
        }
        if workspace.link.is_none() && kind == Kind::BuildOutput && has_unproven(workspace) {
            return (Safety::Review, format!("{last}; not a git checkout, so unverified"));
        }
        (Safety::Safe, format!("regenerable, no running process, {last}"))
    }

    fn generated_candidates(
        &self,
        workspace: &Workspace,
        activity: &WorkspaceActivity,
    ) -> Vec<Candidate> {
        let mut by_kind: BTreeMap<Kind, Vec<&Generated>> = BTreeMap::new();
        for generated in &workspace.generated {
            by_kind.entry(generated.kind).or_default().push(generated);
        }
        by_kind
            .into_iter()
            .map(|(kind, generated)| {
                let (safety, reason) = self.generated_safety(kind, workspace, activity);
                let section = if safety == Safety::Blocked {
                    Section::InUse
                } else if let Some(group) = KeptGroup::for_candidate(kind, safety, &reason) {
                    Section::UsuallyKept(group)
                } else if safety == Safety::Review
                    && kind == Kind::BuildOutput
                    && workspace.link.is_none()
                    && generated.iter().any(|item| item.needs_ignore_proof)
                {
                    Section::UsuallyKept(KeptGroup::UnprovenBuildOutput)
                } else {
                    Section::Ready
                };
                let targets: Vec<Target> =
                    generated.iter().map(|item| self.target(item.node)).collect();
                Candidate {
                    kind,
                    safety,
                    section,
                    ticked: section == Section::Ready,
                    worktree: None,
                    title: self.display_path(workspace.root),
                    detail: count_by_label(&generated),
                    reason,
                    location: workspace.root,
                    size: generated.iter().map(|item| self.tree.node(item.node).size).sum(),
                    frees: targets.iter().map(|target| target.frees).sum(),
                    action: Action::DeleteTrees,
                    targets,
                    occupancy_root: Some(workspace.path.clone()),
                }
            })
            .collect()
    }

    fn worktree_candidates(
        &self,
        workspaces: &[Workspace],
        activities: &[WorkspaceActivity],
    ) -> Vec<Candidate> {
        let mut candidates =
            self.worktree_candidates_with(workspaces, activities, git::merged_pull_requests);
        let worktrees: Vec<PathBuf> = candidates
            .iter()
            .filter(|candidate| candidate.worktree.is_some())
            .filter_map(|candidate| candidate.occupancy_root.clone())
            .collect();
        let worktrees: Vec<&Path> = worktrees.iter().map(PathBuf::as_path).collect();
        attach_threads(&mut candidates, &t3::threads_for(&worktrees));
        candidates
    }

    fn worktree_candidates_with(
        &self,
        workspaces: &[Workspace],
        activities: &[WorkspaceActivity],
        lookup: impl Fn(&Path, &[&str]) -> MergedPullRequests + Sync,
    ) -> Vec<Candidate> {
        if self.environment.depth == Depth::Quick {
            return Vec::new();
        }
        let quiet_threshold = self.config.active_within_minutes * SECONDS_PER_MINUTE;
        let quiet: Vec<(&Workspace, i64)> = workspaces
            .iter()
            .zip(activities)
            .filter(|(workspace, activity)| {
                activity.occupants.is_empty()
                    && !workspace.contains_workspaces
                    && self.idle_seconds(activity.last_activity_unix) >= quiet_threshold
            })
            .map(|(workspace, activity)| {
                (workspace, self.idle_seconds(activity.last_activity_unix))
            })
            .collect();

        let inspected: HashMap<&Path, _> = quiet
            .par_iter()
            .filter(|(workspace, _)| {
                matches!(workspace.link, Some(WorkspaceLink::LinkedWorktree { .. }))
            })
            .map(|(workspace, _)| {
                (workspace.path.as_path(), git::inspect_worktree(&workspace.path))
            })
            .collect();
        let mut branches_by_repository: BTreeMap<&Path, Vec<&str>> = BTreeMap::new();
        for (workspace, _) in &quiet {
            let Some(WorkspaceLink::LinkedWorktree { repository }) = &workspace.link else {
                continue;
            };
            let Some(Ok(state)) = inspected.get(workspace.path.as_path()) else { continue };
            if state.local_changes().is_none() {
                if let Some(branch) = state.branch.as_deref() {
                    branches_by_repository.entry(repository).or_default().push(branch);
                }
            }
        }
        let merged_by_repository: HashMap<&Path, MergedPullRequests> = branches_by_repository
            .into_par_iter()
            .map(|(repository, branches)| (repository, lookup(repository, &branches)))
            .collect();
        let no_merges = MergedPullRequests::new();

        let long_idle = self.config.worktree_idle_days * SECONDS_PER_DAY;
        let mut candidates: Vec<_> = quiet
            .par_iter()
            .filter_map(|&(workspace, idle_seconds)| match &workspace.link {
                Some(WorkspaceLink::LinkedWorktree { repository }) => self
                    .linked_worktree_candidate(
                        workspace,
                        repository,
                        idle_seconds,
                        inspected[workspace.path.as_path()].as_ref(),
                        merged_by_repository.get(repository.as_path()).unwrap_or(&no_merges),
                    ),
                None if workspace.is_worktree_slot && idle_seconds >= long_idle => {
                    Some(self.orphaned_worktree_candidate(workspace, idle_seconds))
                }
                _ => None,
            })
            .collect();
        candidates.extend(workspaces.iter().zip(activities).filter_map(|(workspace, activity)| {
            let Some(WorkspaceLink::LinkedWorktree { repository }) = &workspace.link else {
                return None;
            };
            let reason = self.active_reason(activity)?;
            let node = self.tree.node(workspace.root);
            let folder = self.display_path(workspace.root);
            let branch = workspace
                .git_directory
                .as_ref()
                .and_then(|directory| std::fs::read_to_string(directory.join("HEAD")).ok())
                .and_then(|head| head.trim().strip_prefix("ref: refs/heads/").map(str::to_owned));
            Some(Candidate {
                kind: Kind::Worktree,
                safety: Safety::Blocked,
                section: Section::InUse,
                ticked: false,
                worktree: Some(WorktreeDetails {
                    branch,
                    proof: None,
                    idle_seconds: self.idle_seconds(activity.last_activity_unix),
                    repository: repository
                        .file_name()
                        .unwrap_or(repository.as_os_str())
                        .to_string_lossy()
                        .into_owned(),
                    folder: PathBuf::from(&folder),
                    ignored_local_files: Vec::new(),
                    status_entries: Vec::new(),
                    thread: None,
                }),
                title: folder,
                detail: "linked worktree".to_string(),
                reason,
                location: workspace.root,
                size: node.size,
                frees: node.frees,
                action: Action::Unavailable,
                targets: vec![self.target(workspace.root)],
                occupancy_root: Some(workspace.path.clone()),
            })
        }));
        candidates
    }

    fn linked_worktree_candidate(
        &self,
        workspace: &Workspace,
        repository: &Path,
        idle_seconds: i64,
        inspected: Result<&WorktreeState, &std::io::Error>,
        merged: &MergedPullRequests,
    ) -> Option<Candidate> {
        let is_long_idle = idle_seconds >= self.config.worktree_idle_days * SECONDS_PER_DAY;
        let (state, proof, section, ticked, reason) = match inspected {
            // Removed by someone else while the plan was made: nothing left to offer.
            Err(_) if !workspace.path.exists() => return None,
            Err(error) if is_long_idle => (
                None,
                None,
                Section::NeedsLook(Stuck::UnsavedWork),
                false,
                format!("git could not inspect it: {error}"),
            ),
            Err(_) => return None,
            Ok(state) => {
                let proof = state
                    .branch
                    .as_ref()
                    .and_then(|branch| merged.get(&(branch.clone(), state.head.clone())).copied())
                    .map(Proof::MergedPullRequest)
                    .or_else(|| state.safekeeping().into());
                let (section, ticked) =
                    worktree_offer(state, proof.as_ref(), idle_seconds, self.config)?;
                let reason = worktree_reason(state, proof.as_ref(), section, idle_seconds);
                (Some(state), proof, section, ticked, reason)
            }
        };
        let folder = self.display_path(workspace.root);
        let branch = state.and_then(|state| state.branch.clone());
        let action = match (section, state, &proof) {
            (Section::Ready, Some(state), _) => Action::RemoveWorktree {
                repository: repository.to_path_buf(),
                regenerable: workspace
                    .generated
                    .iter()
                    .map(|generated| self.tree.path(generated.node))
                    .collect(),
                verified_head: state.head.clone(),
            },
            (Section::NeedsLook(_), Some(state), Some(_))
                if state.submodule_work.is_none()
                    && state.opaque_status_path.is_none()
                    && !state.status_entries.is_empty() =>
            {
                Action::RemoveWorktreeWithChanges {
                    repository: repository.to_path_buf(),
                    verified_head: state.head.clone(),
                }
            }
            _ => Action::Unavailable,
        };
        let node = self.tree.node(workspace.root);
        Some(Candidate {
            kind: Kind::Worktree,
            safety: if section == Section::Ready { Safety::Review } else { Safety::Blocked },
            section,
            ticked,
            worktree: Some(WorktreeDetails {
                branch: branch.clone(),
                proof,
                idle_seconds,
                repository: repository
                    .file_name()
                    .unwrap_or(repository.as_os_str())
                    .to_string_lossy()
                    .into_owned(),
                folder: PathBuf::from(&folder),
                ignored_local_files: state
                    .map_or_else(Vec::new, |state| state.ignored_local_files.clone()),
                status_entries: state.map_or_else(Vec::new, WorktreeState::confirmed_entries),
                thread: None,
            }),
            title: folder,
            detail: branch.map_or("detached HEAD".to_string(), |branch| format!("branch {branch}")),
            reason,
            location: workspace.root,
            size: node.size,
            frees: node.frees,
            action,
            targets: vec![self.target(workspace.root)],
            occupancy_root: Some(workspace.path.clone()),
        })
    }

    /// Top-level folders nothing has touched for months. Folders holding git checkouts other
    /// than themselves are left out: their unsaved work cannot be judged from here.
    fn stale_folder_candidates(
        &self,
        workspaces: &[Workspace],
        scratch_directories: &[NodeId],
    ) -> Vec<Candidate> {
        let tree = self.tree;
        let stale_seconds = self.config.stale_folder_days * SECONDS_PER_DAY;
        let minimum_bytes = self.config.stale_folder_megabytes * BYTES_PER_MEGABYTE;
        let stale: Vec<NodeId> = tree
            .children(ROOT)
            .filter(|&folder| {
                let name = tree.name(folder);
                tree.is_directory(folder)
                    && !tree.is_link(folder)
                    && !scratch_directories.contains(&folder)
                    && !name.starts_with('$')
                    && !name.eq_ignore_ascii_case("System Volume Information")
                    && !name.contains(TRASH_MARKER)
                    && !territory::is_operating_system_folder(&tree.path(folder))
                    && tree.node(folder).frees >= minimum_bytes
                    && self.age_seconds(folder) >= stale_seconds
            })
            .filter(|&folder| {
                !workspaces.iter().any(|workspace| {
                    workspace.link.is_some()
                        && workspace.root != folder
                        && tree.is_inside(workspace.root, folder)
                })
            })
            .collect();

        let is_repository = |folder: NodeId| {
            workspaces.iter().any(|workspace| workspace.root == folder && workspace.link.is_some())
        };
        stale
            .par_iter()
            .filter(|&&folder| self.environment.depth == Depth::Thorough || !is_repository(folder))
            .map(|&folder| {
                let untouched =
                    format!("nothing modified for {}", format::age(self.age_seconds(folder)));
                let (safety, reason) = if !is_repository(folder) {
                    (Safety::Review, untouched)
                } else {
                    match git::repository_blocker(&tree.path(folder)) {
                        Ok(None) => (
                            Safety::Review,
                            format!("git repository, clean and pushed; {untouched}"),
                        ),
                        Ok(Some(blocker)) => {
                            (Safety::Blocked, format!("git repository with {blocker}"))
                        }
                        Err(error) => {
                            (Safety::Blocked, format!("git could not inspect it: {error}"))
                        }
                    }
                };
                let node = tree.node(folder);
                Candidate {
                    kind: Kind::StaleFolder,
                    safety,
                    section: Section::UsuallyKept(KeptGroup::StaleFolders),
                    ticked: false,
                    worktree: None,
                    title: self.display_path(folder),
                    detail: format!("{} files", format::count(u64::from(node.file_count))),
                    reason,
                    location: folder,
                    size: node.size,
                    frees: node.frees,
                    action: Action::DeleteTrees,
                    targets: vec![self.target(folder)],
                    occupancy_root: Some(tree.path(folder)),
                }
            })
            .collect()
    }

    fn global_package_candidates(&self, prefix: NodeId) -> Vec<Candidate> {
        let tree = self.tree;
        let Some(modules) = tree.child_named(prefix, "node_modules") else {
            return Vec::new();
        };
        let stale_seconds = self.config.stale_folder_days * SECONDS_PER_DAY;
        let packages: Vec<(String, NodeId)> = tree
            .children(modules)
            .filter(|&entry| tree.is_directory(entry) && !tree.is_link(entry))
            .flat_map(|entry| {
                let name = tree.name(entry).to_string();
                if !name.starts_with('@') {
                    return vec![(name, entry)];
                }
                tree.children(entry)
                    .filter(|&scoped| tree.is_directory(scoped))
                    .map(|scoped| (format!("{name}/{}", tree.name(scoped)), scoped))
                    .collect()
            })
            .filter(|(name, package)| {
                !name.starts_with('.') && self.age_seconds(*package) >= stale_seconds
            })
            .collect();
        let paths: Vec<PathBuf> = packages.iter().map(|(_, package)| tree.path(*package)).collect();
        let occupants = self.environment.processes.occupants(&paths);

        packages
            .into_iter()
            .zip(occupants)
            .map(|((name, package), occupants)| {
                let node = tree.node(package);
                let age = format::age(self.age_seconds(package));
                let (safety, reason) = if occupants.is_empty() {
                    (Safety::Review, "uninstalled through npm; reinstall any time".to_string())
                } else {
                    (Safety::Blocked, format!("running now: {}", describe_occupants(&occupants)))
                };
                Candidate {
                    kind: Kind::GlobalPackage,
                    safety,
                    section: if safety == Safety::Blocked {
                        Section::InUse
                    } else {
                        Section::UsuallyKept(KeptGroup::GlobalCliPackages)
                    },
                    ticked: false,
                    worktree: None,
                    title: name.clone(),
                    detail: format!(
                        "global CLI in {}, not updated for {age}",
                        self.display_path(prefix)
                    ),
                    reason,
                    location: package,
                    size: node.size,
                    frees: node.frees,
                    action: Action::UninstallGlobalPackage {
                        prefix: tree.path(prefix),
                        package: name,
                    },
                    targets: vec![self.target(package)],
                    occupancy_root: Some(tree.path(package)),
                }
            })
            .collect()
    }

    fn orphaned_worktree_candidate(&self, workspace: &Workspace, idle_seconds: i64) -> Candidate {
        let node = self.tree.node(workspace.root);
        let regenerable_files: u32 = workspace
            .generated
            .iter()
            .map(|generated| self.tree.node(generated.node).file_count)
            .sum();
        // Without git metadata nothing can be listed file by file; the whole folder goes.
        Candidate {
            kind: Kind::Worktree,
            safety: Safety::Review,
            section: Section::NeedsLook(Stuck::UnsavedWork),
            ticked: false,
            worktree: None,
            title: self.display_path(workspace.root),
            detail: "leftover folder without git metadata".to_string(),
            reason: format!(
                "idle {}; {} files outside build output cannot be checked against any branch",
                format::age(idle_seconds),
                format::count(u64::from(node.file_count - regenerable_files)),
            ),
            location: workspace.root,
            size: node.size,
            frees: node.frees,
            action: Action::DeleteTrees,
            targets: vec![self.target(workspace.root)],
            occupancy_root: Some(workspace.path.clone()),
        }
    }

    fn scratch_candidates(&self, scratch: NodeId) -> Vec<Candidate> {
        let max_age = self.config.scratch_max_age_days * SECONDS_PER_DAY;
        let (databases, disposable): (Vec<NodeId>, Vec<NodeId>) = self
            .tree
            .children(scratch)
            .filter(|&entry| self.age_seconds(entry) >= max_age)
            .partition(|&entry| holds_database_files(self.tree, entry));

        let days = self.config.scratch_max_age_days;
        let candidate = |entries: Vec<NodeId>, safety, detail: String, reason: &str| Candidate {
            kind: Kind::Scratch,
            safety,
            section: Section::Ready,
            ticked: safety == Safety::Safe,
            worktree: None,
            title: self.display_path(scratch),
            detail,
            reason: reason.to_string(),
            location: scratch,
            size: entries.iter().map(|&entry| self.tree.node(entry).size).sum(),
            frees: entries.iter().map(|&entry| self.tree.node(entry).frees).sum(),
            action: Action::DeleteTrees,
            targets: entries.iter().map(|&entry| self.target(entry)).collect(),
            occupancy_root: None,
        };
        let disposable_detail = format!("{} entries untouched for {days}+ days", disposable.len());
        let databases_detail =
            format!("{} old entries holding SQL Server database files", databases.len());
        vec![
            candidate(
                disposable,
                Safety::Safe,
                disposable_detail,
                "old scratch; anything still open is skipped",
            ),
            candidate(
                databases,
                Safety::Review,
                databases_detail,
                "may still be registered with a LocalDB instance",
            ),
        ]
    }

    fn package_cache_candidates(&self, cache: NodeId) -> Vec<Candidate> {
        let mut candidates = Vec::new();
        if let Some(npx) = self.tree.child_named(cache, "_npx") {
            candidates.extend(self.npx_candidate(npx));
        }
        if let Some(downloads) = self.tree.child_named(cache, "_cacache") {
            let node = self.tree.node(downloads);
            candidates.push(Candidate {
                kind: Kind::PackageCache,
                safety: Safety::Review,
                section: Section::UsuallyKept(KeptGroup::NpmDownloadCache),
                ticked: false,
                worktree: None,
                title: self.display_path(downloads),
                detail: "npm download cache".to_string(),
                reason: "re-downloaded on demand; the next installs are slower".to_string(),
                location: downloads,
                size: node.size,
                frees: node.frees,
                action: Action::DeleteTrees,
                targets: vec![self.target(downloads)],
                occupancy_root: None,
            });
        }
        candidates.extend(self.unlinked_bun_entries_candidate(cache));
        candidates
    }

    fn npx_candidate(&self, npx: NodeId) -> Option<Candidate> {
        let max_age = self.config.npx_max_age_days * SECONDS_PER_DAY;
        let old: Vec<NodeId> = self
            .tree
            .children(npx)
            .filter(|&entry| self.tree.is_directory(entry) && self.age_seconds(entry) >= max_age)
            .collect();
        let paths: Vec<PathBuf> = old.iter().map(|&entry| self.tree.path(entry)).collect();
        let occupants = self.environment.processes.occupants(&paths);
        let unused: Vec<NodeId> = old
            .into_iter()
            .zip(occupants)
            .filter(|(_, occupants)| occupants.is_empty())
            .map(|(entry, _)| entry)
            .collect();
        if unused.is_empty() {
            return None;
        }
        Some(Candidate {
            kind: Kind::PackageCache,
            safety: Safety::Safe,
            section: Section::Ready,
            ticked: true,
            worktree: None,
            title: self.display_path(npx),
            detail: format!(
                "{} npx packages unused for {}+ days",
                unused.len(),
                self.config.npx_max_age_days
            ),
            reason: "npx downloads them again on demand".to_string(),
            location: npx,
            size: unused.iter().map(|&entry| self.tree.node(entry).size).sum(),
            frees: unused.iter().map(|&entry| self.tree.node(entry).frees).sum(),
            action: Action::DeleteTrees,
            targets: unused.iter().map(|&entry| self.target(entry)).collect(),
            occupancy_root: None,
        })
    }

    /// Bun hardlinks cache entries into every `node_modules`; an entry nothing links to is dead
    /// weight. Only a whole-volume scan sees every link, so partial scans propose nothing.
    fn unlinked_bun_entries_candidate(&self, cache: NodeId) -> Option<Candidate> {
        let scanned_whole_volume = self.tree.root_path().parent().is_none();
        if !scanned_whole_volume {
            return None;
        }
        let tree = self.tree;
        let scopes = tree
            .children(cache)
            .filter(|&child| tree.is_directory(child) && tree.name(child).starts_with('@'));
        let unlinked: Vec<NodeId> = std::iter::once(cache)
            .chain(scopes)
            .flat_map(|holder| tree.children(holder))
            .filter(|&entry| {
                tree.is_directory(entry)
                    && !tree.is_link(entry)
                    && tree.name(entry).contains(BUN_ENTRY_MARKER)
                    && !tree.shares_files_outside(entry)
                    && self.age_seconds(entry) >= CACHE_ENTRY_SETTLE_SECONDS
            })
            .collect();
        if unlinked.is_empty() {
            return None;
        }
        Some(Candidate {
            kind: Kind::PackageCache,
            safety: Safety::Safe,
            section: Section::Ready,
            ticked: true,
            worktree: None,
            title: self.display_path(cache),
            detail: format!("{} bun cache entries no project links to", unlinked.len()),
            reason: "link counts are rechecked per entry right before deleting".to_string(),
            location: cache,
            size: unlinked.iter().map(|&entry| tree.node(entry).size).sum(),
            frees: unlinked.iter().map(|&entry| tree.node(entry).frees).sum(),
            action: Action::DeleteUnlinkedCacheEntries,
            targets: unlinked.iter().map(|&entry| self.target(entry)).collect(),
            occupancy_root: None,
        })
    }

    fn recycle_bin_candidate(&self, bin: NodeId) -> Option<Candidate> {
        let node = self.tree.node(bin);
        (node.frees > 0).then(|| Candidate {
            kind: Kind::RecycleBin,
            safety: Safety::Safe,
            section: Section::Ready,
            ticked: true,
            worktree: None,
            title: self.display_path(bin),
            detail: format!("{} deleted files", format::count(u64::from(node.file_count))),
            reason: "already deleted once".to_string(),
            location: bin,
            size: node.size,
            frees: node.frees,
            action: Action::EmptyRecycleBin,
            targets: vec![self.target(bin)],
            occupancy_root: None,
        })
    }

    fn leftover_trash_candidate(&self, leftovers: &[NodeId]) -> Option<Candidate> {
        let first = *leftovers.first()?;
        Some(Candidate {
            kind: Kind::Scratch,
            safety: Safety::Safe,
            section: Section::Ready,
            ticked: true,
            worktree: None,
            title: "interrupted clean-up".to_string(),
            detail: format!("{} half-deleted folders", leftovers.len()),
            reason: "a previous run was stopped while deleting these".to_string(),
            location: first,
            size: leftovers.iter().map(|&node| self.tree.node(node).size).sum(),
            frees: leftovers.iter().map(|&node| self.tree.node(node).frees).sum(),
            action: Action::DeleteTrees,
            targets: leftovers.iter().map(|&node| self.target(node)).collect(),
            occupancy_root: None,
        })
    }

    fn large_file_candidates(&self, mut files: Vec<NodeId>) -> Vec<Candidate> {
        files.sort_by_key(|&file| std::cmp::Reverse(self.tree.node(file).frees));
        files
            .into_iter()
            .take(LARGE_FILES_SHOWN)
            .map(|file| {
                let node = self.tree.node(file);
                Candidate {
                    kind: Kind::LargeFile,
                    safety: Safety::Review,
                    section: Section::UsuallyKept(KeptGroup::LargeFiles),
                    ticked: false,
                    worktree: None,
                    title: self.display_path(file),
                    detail: format!("modified {} ago", format::age(self.age_seconds(file))),
                    reason: "a single large file; only you know whether it is still needed"
                        .to_string(),
                    location: file,
                    size: node.size,
                    frees: node.frees,
                    action: Action::DeleteFiles,
                    targets: vec![self.target(file)],
                    occupancy_root: None,
                }
            })
            .collect()
    }
}

fn has_unproven(workspace: &Workspace) -> bool {
    workspace.generated.iter().any(|generated| generated.needs_ignore_proof)
}

fn worktree_offer(
    state: &WorktreeState,
    proof: Option<&Proof>,
    idle_seconds: i64,
    config: &Config,
) -> Option<(Section, bool)> {
    let long_idle = idle_seconds >= config.worktree_idle_days * SECONDS_PER_DAY;
    if state.local_changes().is_some() || proof.is_none() {
        let stuck = if proof.is_none()
            || state.submodule_work.is_some()
            || state.opaque_status_path.is_some()
        {
            Stuck::UnsavedWork
        } else {
            stuck_kind(state)
        };
        return long_idle.then_some((Section::NeedsLook(stuck), false));
    }
    if proof == Some(&Proof::OwnBranchOnly) {
        return long_idle.then_some((Section::Ready, false));
    }
    // A pull request merged at this exact commit means the work is done; no need to wait.
    if matches!(proof, Some(Proof::MergedPullRequest(_))) {
        return Some((Section::Ready, true));
    }
    (idle_seconds >= config.build_output_idle_hours * SECONDS_PER_HOUR)
        .then_some((Section::Ready, true))
}

/// A stray file is one untracked file or folder; several untracked entries are treated as
/// work, like the plan documents a worktree collects.
/// Names each worktree's T3 Code thread. A worktree whose thread is still open may still be
/// needed by it, so it is never ticked by default.
fn attach_threads(candidates: &mut [Candidate], threads: &HashMap<PathBuf, t3::Thread>) {
    for candidate in candidates {
        let Some(root) = &candidate.occupancy_root else { continue };
        let Some(details) = &mut candidate.worktree else { continue };
        details.thread = threads.get(root).cloned();
        if details.thread.as_ref().is_some_and(|thread| thread.open) {
            candidate.ticked = false;
        }
    }
}

pub(crate) fn stuck_kind(state: &WorktreeState) -> Stuck {
    let entries = &state.status_entries;
    if entries.iter().any(|entry| entry.change == Change::Modified) {
        Stuck::UnsavedWork
    } else if entries.iter().any(|entry| entry.change == Change::Deleted) {
        Stuck::HalfRemoved
    } else if state.untracked_roots.len() <= 1 {
        Stuck::StrayFiles
    } else {
        Stuck::UnsavedWork
    }
}

fn worktree_reason(
    state: &WorktreeState,
    proof: Option<&Proof>,
    section: Section,
    idle_seconds: i64,
) -> String {
    let idle = format::age(idle_seconds);
    if section == Section::Ready {
        let reason = match proof {
            Some(Proof::MergedPullRequest(number)) => format!(
                "PR #{number} merged at this exact commit, nothing uncommitted, idle {idle}"
            ),
            Some(Proof::InBranch(other)) => format!(
                "idle {idle}, nothing uncommitted, every commit is also in local branch {other}"
            ),
            Some(Proof::Pushed) => format!("idle {idle}, nothing uncommitted, everything pushed"),
            Some(Proof::OwnBranchOnly) => format!(
                "idle {idle}, nothing uncommitted; its commits exist only in this local branch"
            ),
            None => unreachable!("a ready worktree has proof"),
        };
        return removable_worktree_reason(state, &reason);
    }
    let mut changes = Vec::new();
    for (change, label) in [
        (Change::Deleted, "missing tracked"),
        (Change::New, "untracked"),
        (Change::Modified, "modified tracked"),
    ] {
        let mut paths = state.status_entries.iter().filter(|entry| entry.change == change);
        let Some(first) = paths.next() else { continue };
        let mut locations = BTreeMap::new();
        let mut count = 0;
        for entry in std::iter::once(first).chain(paths) {
            count += 1;
            // Name the top-level folders, which say more than the deepest ones.
            let mut components = entry.path.components();
            if let (Some(top), Some(_)) = (components.next(), components.next()) {
                *locations.entry(Path::new(top.as_os_str())).or_insert(0_u64) += 1;
            }
        }
        if count == 1 {
            changes.push(format!("{label} file {}", first.path.display()));
        } else {
            let mut locations: Vec<_> = locations.into_iter().collect();
            locations.sort_unstable_by_key(|&(path, count)| (std::cmp::Reverse(count), path));
            let examples = locations
                .iter()
                .take(3)
                .map(|(path, _)| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let suffix =
                if examples.is_empty() { String::new() } else { format!(" under {examples}") };
            changes.push(format!("{} {label} files{suffix}", format::count(count)));
        }
    }
    if section == Section::NeedsLook(Stuck::HalfRemoved) && changes.len() == 1 {
        changes.push("nothing modified or added".to_string());
    }
    if let Some(work) = &state.submodule_work {
        changes.push(work.clone());
    }
    if let Some(path) = &state.opaque_status_path {
        changes.push(format!("{} cannot be checked file by file", path.display()));
    }
    let saved = match proof {
        Some(Proof::MergedPullRequest(number)) => {
            format!("PR #{number} merged at this exact commit.")
        }
        Some(Proof::Pushed) => "HEAD is on a remote branch.".to_string(),
        Some(Proof::InBranch(branch)) => format!("HEAD is also in local branch {branch}."),
        Some(Proof::OwnBranchOnly) => {
            "Its commits are only in its own branch, which stays.".to_string()
        }
        None => "HEAD is detached and its commits exist nowhere else.".to_string(),
    };
    if changes.is_empty() {
        saved
    } else {
        format!("{}. {saved}", changes.join(", "))
    }
}

fn removable_worktree_reason(state: &WorktreeState, proof: &str) -> String {
    let saved = match state.branch {
        Some(_) => format!("{proof}; the branch is kept"),
        None => proof.to_string(),
    };
    if state.ignored_local_files.is_empty() {
        return saved;
    }
    let examples: Vec<&str> =
        state.ignored_local_files.iter().take(3).map(String::as_str).collect();
    format!(
        "{saved}. Loses {} git-ignored local files, e.g. {}",
        state.ignored_local_files.len(),
        examples.join(", ")
    )
}

fn count_by_label(generated: &[&Generated]) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for item in generated {
        *counts.entry(item.label).or_default() += 1;
    }
    counts
        .into_iter()
        .map(
            |(label, count)| {
                if count == 1 {
                    label.to_string()
                } else {
                    format!("{label} ×{count}")
                }
            },
        )
        .collect::<Vec<_>>()
        .join(", ")
}

fn holds_database_files(tree: &Tree, node: NodeId) -> bool {
    if !tree.is_directory(node) {
        let name = tree.name(node).to_ascii_lowercase();
        return name.ends_with(".mdf") || name.ends_with(".ldf");
    }
    tree.children(node).any(|child| holds_database_files(tree, child))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity::RunningProcess;
    use crate::scan::{scan, ScanProgress};
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::{Duration, SystemTime};

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;

    #[test]
    fn a_worktree_whose_t3_thread_is_open_is_left_unticked() {
        let worktree = |folder: &str| Candidate {
            kind: Kind::Worktree,
            safety: Safety::Review,
            section: Section::Ready,
            ticked: true,
            worktree: Some(WorktreeDetails {
                branch: Some("feature".into()),
                proof: Some(Proof::Pushed),
                idle_seconds: 20 * SECONDS_PER_HOUR,
                repository: "FSP-Horizon".into(),
                folder: folder.into(),
                ignored_local_files: Vec::new(),
                status_entries: Vec::new(),
                thread: None,
            }),
            title: folder.into(),
            detail: String::new(),
            reason: "idle 20h, nothing uncommitted, everything pushed".into(),
            location: ROOT,
            size: 0,
            frees: 0,
            action: Action::Unavailable,
            targets: Vec::new(),
            occupancy_root: Some(PathBuf::from(format!(r"D:\worktrees\{folder}"))),
        };
        let mut candidates = [worktree("open"), worktree("settled"), worktree("unknown")];
        let thread = |title: &str, open| t3::Thread { id: title.into(), title: title.into(), open };
        let threads = HashMap::from([
            (PathBuf::from(r"D:\worktrees\open"), thread("Observability", true)),
            (PathBuf::from(r"D:\worktrees\settled"), thread("QICS hours", false)),
        ]);

        attach_threads(&mut candidates, &threads);

        let [open, settled, unknown] = &candidates;
        assert!(!open.ticked);
        assert_eq!(open.worktree.as_ref().unwrap().thread, Some(thread("Observability", true)));
        assert!(settled.ticked);
        assert_eq!(settled.worktree.as_ref().unwrap().thread, Some(thread("QICS hours", false)));
        assert!(unknown.ticked);
        assert_eq!(unknown.worktree.as_ref().unwrap().thread, None);
    }

    #[test]
    fn worktree_sections_and_default_ticks_follow_proof_and_idle_time() {
        let config = Config::default();
        let clean = WorktreeState::default();
        let dirty = WorktreeState { untracked_files: 1, ..WorktreeState::default() };
        let notes = WorktreeState {
            untracked_files: 2,
            untracked_roots: vec![PathBuf::from(r"plans\a.md"), PathBuf::from("tmp-diag")],
            ..WorktreeState::default()
        };
        let six_hours = 6 * SECONDS_PER_HOUR;
        let seven_days = 7 * SECONDS_PER_DAY;
        let ready = Some((Section::Ready, true));
        let stuck = |kind| Some((Section::NeedsLook(kind), false));
        for (state, proof, idle, expected) in [
            (&clean, Some(Proof::Pushed), six_hours - 1, None),
            (&clean, Some(Proof::Pushed), six_hours, ready),
            (&clean, Some(Proof::MergedPullRequest(23)), 0, ready),
            (&clean, Some(Proof::MergedPullRequest(23)), six_hours, ready),
            (&clean, Some(Proof::InBranch("main".into())), six_hours, ready),
            (&clean, Some(Proof::OwnBranchOnly), seven_days - 1, None),
            (&clean, Some(Proof::OwnBranchOnly), seven_days, Some((Section::Ready, false))),
            (&clean, None, seven_days, stuck(Stuck::UnsavedWork)),
            (&dirty, Some(Proof::Pushed), six_hours, None),
            (&dirty, Some(Proof::Pushed), seven_days - 1, None),
            (&dirty, Some(Proof::Pushed), seven_days, stuck(Stuck::StrayFiles)),
            (&dirty, None, seven_days, stuck(Stuck::UnsavedWork)),
            (&notes, Some(Proof::Pushed), seven_days, stuck(Stuck::UnsavedWork)),
        ] {
            assert_eq!(
                worktree_offer(state, proof.as_ref(), idle, &config),
                expected,
                "{state:?} {proof:?} {idle}"
            );
        }
    }

    #[test]
    fn stopping_offers_preserves_the_rest_of_the_config() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".reclaim.json");
        let original = serde_json::json!({"root": "D:\\", "future_key": {"value": true}});
        fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        stop_offering_at(&path, KeptGroup::NpmDownloadCache).unwrap();
        stop_offering_at(&path, KeptGroup::YoungDependencies).unwrap();
        stop_offering_at(&path, KeptGroup::NpmDownloadCache).unwrap();
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(
            saved,
            serde_json::json!({
                "root": "D:\\", "future_key": {"value": true},
                "stop_offering": ["npm_download_cache", "young_dependencies"],
            })
        );
        let config: Config = serde_json::from_value(saved).unwrap();
        assert_eq!(
            config.stop_offering,
            [KeptGroup::NpmDownloadCache, KeptGroup::YoungDependencies]
        );
    }

    fn write(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![1u8; 8192]).unwrap();
    }

    fn set_age(path: &Path, seconds: u64) {
        if path.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                set_age(&entry.unwrap().path(), seconds);
            }
        }
        let handle = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap();
        handle.set_modified(SystemTime::now() - Duration::from_secs(seconds)).unwrap();
    }

    fn plan_with(root: &Path, processes: ProcessSnapshot) -> Plan {
        let tree = scan(root, &ScanProgress::default()).unwrap();
        let config = Config {
            root: root.to_path_buf(),
            minimum_candidate_megabytes: 0,
            stale_folder_megabytes: 0,
            ..Config::default()
        };
        let sessions = AgentSessions::none();
        let environment = Environment {
            processes: &processes,
            sessions: &sessions,
            now_unix: crate::winfs::unix_seconds_now(),
            depth: Depth::Thorough,
        };
        build_plan(&tree, &config, &environment)
    }

    fn plan(root: &Path) -> Plan {
        plan_with(root, ProcessSnapshot::default())
    }

    fn only(plan: &Plan, kind: Kind) -> &Candidate {
        let matching: Vec<&Candidate> =
            plan.candidates.iter().filter(|candidate| candidate.kind == kind).collect();
        assert_eq!(matching.len(), 1, "expected one {kind:?}, got {:#?}", plan.candidates);
        matching[0]
    }

    fn dotnet_project(root: &Path) -> PathBuf {
        let project = root.join("service");
        write(&project.join("Service.csproj"));
        write(&project.join("Program.cs"));
        write(&project.join("bin/Debug/net10.0/Service.dll"));
        write(&project.join("obj/project.assets.json"));
        project
    }

    #[test]
    fn idle_project_offers_its_build_output_as_safe() {
        let root = tempfile::tempdir().unwrap();
        let project = dotnet_project(root.path());
        set_age(&project, 30 * DAY);

        let plan = plan(root.path());

        let build_output = only(&plan, Kind::BuildOutput);
        assert_eq!(build_output.safety, Safety::Safe);
        assert_eq!(build_output.targets.len(), 2);
        assert!(build_output
            .targets
            .iter()
            .all(|target| { target.path.ends_with("bin") || target.path.ends_with("obj") }));
    }

    #[test]
    fn dirty_worktrees_skip_github_and_clean_ones_use_batched_proof() {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().join("repo");
        fs::create_dir(&repository).unwrap();
        let run = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&repository)
                .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };
        run(&["init", "--quiet"]);
        write(&repository.join("readme.md"));
        run(&["add", "."]);
        run(&["commit", "--quiet", "-m", "initial"]);
        let worktree = root.path().join("worktree");
        run(&["worktree", "add", "--quiet", "-b", "feature", worktree.to_str().unwrap()]);
        for dirty in [true, false] {
            fs::write(
                worktree.join("readme.md"),
                if dirty { vec![2u8; 8192] } else { vec![1u8; 8192] },
            )
            .unwrap();
            let tree = scan(root.path(), &ScanProgress::default()).unwrap();
            let config = Config::default();
            let processes = ProcessSnapshot::default();
            let sessions = AgentSessions::none();
            let environment = Environment {
                processes: &processes,
                sessions: &sessions,
                now_unix: crate::winfs::unix_seconds_now() + 30 * DAY as i64,
                depth: Depth::Thorough,
            };
            let mut discovery = Discovery::new(&tree, &config);
            discovery.run();
            let activities = workspace_activities(&tree, &discovery.workspaces, &environment);
            let builder = Builder { tree: &tree, config: &config, environment: &environment };
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let candidates = builder.worktree_candidates_with(
                &discovery.workspaces,
                &activities,
                |_, branches| {
                    assert!(!dirty, "dirty worktrees must not wait for GitHub");
                    calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    assert_eq!(branches, &["feature"]);
                    let state = git::inspect_worktree(&worktree).unwrap();
                    MergedPullRequests::from([(("feature".into(), state.head), 42)])
                },
            );
            assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), usize::from(!dirty));
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].safety, if dirty { Safety::Blocked } else { Safety::Review });
            if !dirty {
                assert!(candidates[0].reason.contains("PR #42 merged at this exact commit"));
            }
        }
    }

    #[test]
    fn source_edited_minutes_ago_blocks_the_whole_workspace() {
        let root = tempfile::tempdir().unwrap();
        let project = dotnet_project(root.path());
        set_age(&project, 30 * DAY);
        write(&project.join("Program.cs"));

        let plan = plan(root.path());

        let build_output = only(&plan, Kind::BuildOutput);
        assert_eq!(build_output.safety, Safety::Blocked);
        assert!(build_output.reason.contains("source edit"), "{}", build_output.reason);
    }

    #[test]
    fn source_edited_hours_ago_needs_review() {
        let root = tempfile::tempdir().unwrap();
        let project = dotnet_project(root.path());
        set_age(&project, 30 * DAY);
        set_age(&project.join("Program.cs"), 2 * HOUR);

        let plan = plan(root.path());

        let output = only(&plan, Kind::BuildOutput);
        assert_eq!(output.safety, Safety::Review);
        assert_eq!(output.section, Section::Ready);
        assert!(output.ticked);
    }

    #[test]
    fn running_process_blocks_an_otherwise_idle_workspace() {
        let root = tempfile::tempdir().unwrap();
        let project = dotnet_project(root.path());
        set_age(&project, 30 * DAY);
        let watcher = RunningProcess {
            pid: 7,
            name: "dotnet.exe".to_string(),
            working_directory: Some(project.join("bin").to_string_lossy().into_owned()),
            ..RunningProcess::default()
        };

        let plan = plan_with(root.path(), ProcessSnapshot::of(vec![watcher]));

        let build_output = only(&plan, Kind::BuildOutput);
        assert_eq!(build_output.safety, Safety::Blocked);
        assert_eq!(build_output.section, Section::InUse);
        assert!(!build_output.ticked);
        assert!(build_output.reason.contains("dotnet.exe"), "{}", build_output.reason);
    }

    #[test]
    fn folders_merely_named_bin_are_not_build_output() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("crate/Cargo.toml"));
        write(&root.path().join("crate/src/bin/tool.rs"));
        write(&root.path().join("scripts/bin/deploy.ps1"));
        write(&root.path().join("scripts/obj/model.obj"));
        set_age(root.path(), 30 * DAY);

        let plan = plan(root.path());

        assert!(plan.candidates.iter().all(|candidate| candidate.kind != Kind::BuildOutput));
    }

    #[test]
    fn dependencies_wait_longer_than_build_output() {
        let root = tempfile::tempdir().unwrap();
        for (project, idle_days) in [("recent", 3), ("old", 30)] {
            let project_root = root.path().join(project);
            write(&project_root.join("package.json"));
            write(&project_root.join("node_modules/left-pad/index.js"));
            set_age(&project_root, idle_days * DAY);
        }

        let plan = plan(root.path());

        let safety_of = |title: &str| {
            plan.candidates.iter().find(|candidate| candidate.title == title).unwrap().safety
        };
        assert_eq!(safety_of("recent"), Safety::Review);
        assert_eq!(safety_of("old"), Safety::Safe);
    }

    #[test]
    fn globally_installed_packages_are_never_project_dependencies() {
        let root = tempfile::tempdir().unwrap();
        let prefix = root.path().join("npm-global");
        write(&prefix.join("package.json"));
        write(&prefix.join("some-cli.cmd"));
        write(&prefix.join("some-cli.ps1"));
        write(&prefix.join("node_modules/some-cli/package.json"));
        write(&prefix.join("node_modules/some-cli/node_modules/dep/index.js"));
        write(&prefix.join("node_modules/@scope/other-cli/package.json"));
        set_age(&prefix, 200 * DAY);

        let plan = plan(root.path());

        assert!(plan.candidates.iter().all(|candidate| candidate.kind != Kind::Dependencies));
        let mut packages: Vec<&str> = plan
            .candidates
            .iter()
            .filter(|candidate| candidate.kind == Kind::GlobalPackage)
            .map(|candidate| candidate.title.as_str())
            .collect();
        packages.sort_unstable();
        assert_eq!(packages, ["@scope/other-cli", "some-cli"]);
        assert!(plan.candidates.iter().all(|candidate| candidate.safety != Safety::Safe));
    }

    #[test]
    fn only_old_scratch_is_offered_and_database_files_need_review() {
        let root = tempfile::tempdir().unwrap();
        let scratch = root.path().join("tmp");
        write(&scratch.join("old-run/output.log"));
        write(&scratch.join("old-database/test.mdf"));
        set_age(&scratch, 30 * DAY);
        write(&scratch.join("fresh.log"));

        let plan = plan(root.path());

        let scratch_candidates: Vec<&Candidate> =
            plan.candidates.iter().filter(|candidate| candidate.kind == Kind::Scratch).collect();
        let target_names = |safety: Safety| -> Vec<String> {
            scratch_candidates
                .iter()
                .filter(|candidate| candidate.safety == safety)
                .flat_map(|candidate| &candidate.targets)
                .map(|target| target.path.file_name().unwrap().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(target_names(Safety::Safe), ["old-run"]);
        assert_eq!(target_names(Safety::Review), ["old-database"]);
    }

    #[test]
    fn stale_folders_are_offered_unless_they_hold_git_checkouts() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("archive/recording.wav"));
        write(&root.path().join("holder/project/.git/HEAD"));
        write(&root.path().join("holder/project/notes.md"));
        set_age(root.path(), 200 * DAY);
        write(&root.path().join("current/notes.md"));

        let plan = plan(root.path());

        let stale = only(&plan, Kind::StaleFolder);
        assert_eq!(stale.title, "archive");
        assert_eq!(stale.safety, Safety::Review);
    }

    #[test]
    fn nested_targets_are_counted_once() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("archive");
        write(&project.join("package.json"));
        write(&project.join("node_modules/left-pad/index.js"));
        set_age(root.path(), 200 * DAY);
        let tree = scan(root.path(), &ScanProgress::default()).unwrap();
        let mut plan = plan(root.path());

        let everything = plan.frees_together(&tree, |_| true);

        assert_eq!(everything, tree.node(ROOT).frees);
        assert!(plan.candidates.len() >= 2);

        let worktree = plan
            .candidates
            .iter()
            .position(|candidate| candidate.kind == Kind::StaleFolder)
            .unwrap();
        let dependencies = plan
            .candidates
            .iter()
            .position(|candidate| candidate.kind == Kind::Dependencies)
            .unwrap();
        plan.candidates[worktree].kind = Kind::Worktree;
        plan.candidates[worktree].section = Section::Ready;
        assert_eq!(plan.folded_into_worktree(&tree, dependencies), Some(worktree));
        assert_eq!(
            plan.worktree_build_output(&tree, worktree),
            (vec![dependencies], plan.candidates[dependencies].frees)
        );
    }
}
