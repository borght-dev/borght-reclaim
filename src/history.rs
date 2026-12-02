use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::clean::{CleanReport, TargetResult};
use crate::plan::{Candidate, KeptGroup, Section};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecentCleanups {
    pub runs: Vec<Cleanup>,
    pub total_freed_bytes: u64,
    pub since_ms: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Cleanup {
    pub started_ms: i64,
    pub drive: String,
    pub items: usize,
    pub freed_bytes: u64,
    pub skipped: usize,
    pub failed: usize,
    pub stopped: usize,
    pub first_skipped: Option<CleanupTarget>,
    pub first_failed: Option<CleanupTarget>,
    pub finished_targets: usize,
    pub total_targets: usize,
    pub interrupted: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CleanupTarget {
    pub path: PathBuf,
    pub error: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct KeptHistory {
    pub offered: usize,
    pub removed: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CleanProblem {
    pub at_ms: i64,
    pub path: PathBuf,
    pub error: String,
}

#[derive(Clone)]
pub struct History {
    inner: Arc<Mutex<Store>>,
    session: i64,
}

struct Store {
    connection: Connection,
    error: Option<String>,
}

pub struct Run {
    history: History,
    root: PathBuf,
    id: Option<i64>,
}

pub fn file_path() -> Result<PathBuf, String> {
    let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is missing")?;
    Ok(PathBuf::from(local).join("borght-reclaim").join("history.sqlite3"))
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}

impl History {
    pub fn open(source: &str) -> Result<Self, String> {
        Self::open_at(&file_path()?, source)
    }

    fn open_at(path: &Path, source: &str) -> Result<Self, String> {
        let open = || -> Result<Self, Box<dyn std::error::Error>> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let connection = Connection::open(path)?;
            connection.busy_timeout(Duration::from_secs(2))?;
            let version: i64 =
                connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if version > 1 {
                return Err(format!("unsupported history schema {version}").into());
            }
            connection.execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=FULL;
                 PRAGMA foreign_keys=ON;
                 BEGIN IMMEDIATE;
                 CREATE TABLE IF NOT EXISTS sessions (
                     id INTEGER PRIMARY KEY, started_ms INTEGER NOT NULL,
                     source TEXT NOT NULL, version TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS events (
                     id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL REFERENCES sessions(id),
                     at_ms INTEGER NOT NULL, kind TEXT NOT NULL, root TEXT NOT NULL,
                     run_id INTEGER REFERENCES events(id), payload TEXT NOT NULL CHECK(json_valid(payload))
                 );
                 CREATE INDEX IF NOT EXISTS events_kind_time ON events(kind, at_ms);
                 CREATE INDEX IF NOT EXISTS events_run ON events(run_id);
                 PRAGMA user_version=1;
                 COMMIT;",
            )?;
            connection.execute(
                "INSERT INTO sessions(started_ms, source, version) VALUES (?1, ?2, ?3)",
                params![now_ms(), source, env!("CARGO_PKG_VERSION")],
            )?;
            let session = connection.last_insert_rowid();
            Ok(Self { inner: Arc::new(Mutex::new(Store { connection, error: None })), session })
        };
        open().map_err(|error| format!("cleanup history {}: {error}", path.display()))
    }

    pub fn error(&self) -> Option<String> {
        self.inner.lock().unwrap().error.clone()
    }

    pub fn record(&self, root: &Path, kind: &str, payload: impl Serialize) -> Option<i64> {
        self.insert(root, kind, None, payload)
    }

    fn insert(
        &self,
        root: &Path,
        kind: &str,
        run: Option<i64>,
        payload: impl Serialize,
    ) -> Option<i64> {
        let mut store = self.inner.lock().unwrap();
        let write = || -> Result<i64, Box<dyn std::error::Error>> {
            let payload = serde_json::to_string(&payload)?;
            store.connection.execute(
                "INSERT INTO events(session_id, at_ms, kind, root, run_id, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![self.session, now_ms(), kind, root.to_string_lossy(), run, payload],
            )?;
            Ok(store.connection.last_insert_rowid())
        };
        match write() {
            Ok(id) => Some(id),
            Err(error) => {
                let message = format!("cleanup history could not be saved: {error}");
                if store.error.is_none() {
                    eprintln!("{message}");
                }
                store.error = Some(message);
                None
            }
        }
    }

    pub fn start_clean(&self, root: &Path, candidates: &[Candidate]) -> Run {
        let id = self.record(root, "clean_started", json!({"candidates": candidates}));
        Run { history: self.clone(), root: root.to_path_buf(), id }
    }

    pub fn recent_cleanups(&self, limit: usize) -> rusqlite::Result<RecentCleanups> {
        let store = self.inner.lock().unwrap();
        let (since_ms, total_freed_bytes) = store.connection.query_row(
            "SELECT (SELECT MIN(at_ms) FROM events WHERE kind='clean_started'),
                    COALESCE(SUM(MAX(0, json_extract(payload, '$.free_bytes_after')
                                      - json_extract(payload, '$.free_bytes_before'))), 0)
             FROM events WHERE kind='clean_finished'",
            [],
            |row| Ok((row.get(0)?, row.get::<_, i64>(1)? as u64)),
        )?;
        let mut statement = store.connection.prepare(
            "WITH recent AS (
                SELECT id, at_ms, root, payload FROM events WHERE kind='clean_started'
                ORDER BY at_ms DESC, id DESC LIMIT ?1
             ), outcomes AS (
                SELECT target.id, target.run_id,
                       json_extract(target.payload, '$.path') AS path,
                       json_extract(target.payload, '$.outcome.Skipped') AS skipped,
                       json_extract(target.payload, '$.outcome.Failed') AS failed
                FROM events target JOIN recent ON recent.id=target.run_id
                WHERE target.kind='target_finished'
             ), counts AS (
                SELECT recent.id, COUNT(outcomes.id) AS logged,
                       COUNT(*) FILTER (WHERE skipped != 'cancelled') AS skipped,
                       COUNT(*) FILTER (WHERE failed IS NOT NULL) AS failed,
                       COUNT(*) FILTER (WHERE skipped = 'cancelled') AS cancelled,
                       MIN(outcomes.id) FILTER (WHERE skipped != 'cancelled') AS first_skipped,
                       MIN(outcomes.id) FILTER (WHERE failed IS NOT NULL) AS first_failed
                FROM recent LEFT JOIN outcomes ON outcomes.run_id=recent.id GROUP BY recent.id
             )
             SELECT recent.at_ms, recent.root,
                    COALESCE(json_array_length(recent.payload, '$.candidates'), 0),
                    MAX(0, COALESCE(json_extract(finish.payload, '$.free_bytes_after')
                                   - json_extract(finish.payload, '$.free_bytes_before'), 0)),
                    counts.skipped, counts.failed, counts.logged-counts.cancelled,
                    MAX(counts.logged, COALESCE(json_extract(finish.payload, '$.targets'), (
                        SELECT COUNT(*) FROM json_each(recent.payload, '$.candidates') c,
                                             json_each(c.value, '$.targets')
                    ))),
                    skipped.path, skipped.skipped, failed.path, failed.failed,
                    finish.id IS NULL, counts.cancelled
             FROM recent
             JOIN counts ON counts.id=recent.id
             LEFT JOIN events finish ON finish.run_id=recent.id AND finish.kind='clean_finished'
             LEFT JOIN outcomes skipped ON skipped.id=counts.first_skipped
             LEFT JOIN outcomes failed ON failed.id=counts.first_failed
             ORDER BY recent.at_ms DESC, recent.id DESC",
        )?;
        let rows = statement.query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
            let root = PathBuf::from(row.get::<_, String>(1)?);
            let drive = root.components().next().map_or_else(String::new, |component| {
                component.as_os_str().to_string_lossy().into_owned()
            });
            let target = |path, error| match row.get::<_, Option<String>>(path)? {
                Some(path) => {
                    Ok(Some(CleanupTarget { path: PathBuf::from(path), error: row.get(error)? }))
                }
                None => Ok::<_, rusqlite::Error>(None),
            };
            let finished_targets = row.get::<_, i64>(6)? as usize;
            let total_targets = row.get::<_, i64>(7)? as usize;
            let interrupted = row.get::<_, bool>(12)?;
            let cancelled_targets = row.get::<_, i64>(13)? as usize;
            Ok(Cleanup {
                started_ms: row.get(0)?,
                drive,
                items: row.get::<_, i64>(2)? as usize,
                freed_bytes: row.get::<_, i64>(3)? as u64,
                skipped: row.get::<_, i64>(4)? as usize,
                failed: row.get::<_, i64>(5)? as usize,
                stopped: if interrupted {
                    total_targets.saturating_sub(finished_targets)
                } else {
                    cancelled_targets
                },
                first_skipped: target(8, 9)?,
                first_failed: target(10, 11)?,
                finished_targets,
                total_targets,
                interrupted,
            })
        })?;
        Ok(RecentCleanups { runs: rows.collect::<Result<_, _>>()?, total_freed_bytes, since_ms })
    }

    pub fn usually_kept_history(&self) -> rusqlite::Result<BTreeMap<KeptGroup, KeptHistory>> {
        let store = self.inner.lock().unwrap();
        let mut runs = store.connection.prepare(
            "SELECT run.id, run.payload, COALESCE(
                (SELECT json_extract(request.payload, '$.offered')
                 FROM events request
                 WHERE request.kind='clean_requested' AND request.session_id=run.session_id
                   AND request.root=run.root AND request.id < run.id
                   AND request.id > COALESCE((
                       SELECT MAX(prior.id) FROM events prior WHERE prior.kind='clean_started'
                       AND prior.session_id=run.session_id AND prior.root=run.root AND prior.id < run.id
                   ), 0)
                 ORDER BY request.id DESC LIMIT 1),
                (SELECT json_extract(offer.payload, '$.candidates')
                 FROM events offer
                 WHERE offer.kind='plan_offered' AND offer.session_id=run.session_id
                   AND offer.root=run.root AND offer.id < run.id
                 ORDER BY offer.id DESC LIMIT 1)
             ) FROM events run WHERE run.kind='clean_started'",
        )?;
        let mut targets = store.connection.prepare(
            "SELECT json_extract(payload, '$.path') FROM events
             WHERE run_id=?1 AND kind='target_finished' AND json_extract(payload, '$.outcome')='Removed'",
        )?;
        let mut groups = BTreeMap::<KeptGroup, KeptHistory>::new();
        let rows = runs.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?))
        })?;
        for row in rows {
            let (run, started, offered) = row?;
            let Some(offered) = offered else { continue };
            let Ok(offered) = serde_json::from_str::<Vec<Value>>(&offered) else { continue };
            let Ok(started) = serde_json::from_str::<Value>(&started) else { continue };
            let Some(chosen) = started["candidates"].as_array() else { continue };
            let removed: HashSet<String> =
                targets.query_map([run], |row| row.get(0))?.collect::<Result<_, _>>()?;
            let selected_targets: HashSet<_> = chosen
                .iter()
                .filter_map(|candidate| Some((kept_group(candidate)?, target_paths(candidate)?)))
                .collect();
            for candidate in &offered {
                let Some(group) = kept_group(candidate) else { continue };
                let counts = groups.entry(group).or_default();
                counts.offered += 1;
                let was_removed = target_paths(candidate).is_some_and(|paths| {
                    !paths.is_empty()
                        && paths.iter().all(|path| removed.contains(*path))
                        && selected_targets.contains(&(group, paths))
                });
                counts.removed += usize::from(was_removed);
            }
        }
        Ok(groups)
    }

    pub fn last_failed_or_skipped_under(
        &self,
        folder: &Path,
    ) -> rusqlite::Result<Option<CleanProblem>> {
        let store = self.inner.lock().unwrap();
        let folder = normalize_history_path(folder);
        let mut statement = store.connection.prepare(
            "SELECT at_ms, json_extract(payload, '$.path'),
                    COALESCE(json_extract(payload, '$.outcome.Failed'),
                             json_extract(payload, '$.outcome.Skipped')) AS problem
             FROM events WHERE kind='target_finished' AND problem IS NOT NULL
                 AND COALESCE(json_extract(payload, '$.outcome.Skipped'), '') != 'cancelled'
             ORDER BY at_ms DESC, id DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(CleanProblem {
                at_ms: row.get(0)?,
                path: PathBuf::from(row.get::<_, String>(1)?),
                error: row.get(2)?,
            })
        })?;
        for row in rows {
            let problem = row?;
            let target = normalize_history_path(&problem.path);
            if target.starts_with(&folder) {
                return Ok(Some(problem));
            }
        }
        Ok(None)
    }
}

fn normalize_history_path(path: &Path) -> PathBuf {
    let path = path.to_string_lossy().replace('/', "\\").to_lowercase();
    PathBuf::from(path.strip_prefix(r"\\?\").unwrap_or(&path))
}

fn kept_group(candidate: &Value) -> Option<KeptGroup> {
    if let Some(section) = candidate.get("section") {
        return match Section::deserialize(section).ok()? {
            Section::UsuallyKept(group) => Some(group),
            _ => None,
        };
    }
    let kind = crate::plan::Kind::deserialize(candidate.get("kind")?).ok()?;
    let safety = crate::plan::Safety::deserialize(candidate.get("safety")?).ok()?;
    KeptGroup::for_candidate(kind, safety, candidate["reason"].as_str().unwrap_or_default())
}

fn target_paths(candidate: &Value) -> Option<Vec<&str>> {
    let mut paths: Vec<_> = candidate["targets"]
        .as_array()?
        .iter()
        .map(|target| target["path"].as_str())
        .collect::<Option<_>>()?;
    paths.sort_unstable();
    Some(paths)
}

impl Run {
    pub fn target(&self, result: &TargetResult) {
        if self.id.is_some() {
            self.history.insert(&self.root, "target_finished", self.id, result);
        }
    }

    pub fn finish(&self, report: &CleanReport, cancelled: bool) {
        if self.id.is_some() {
            self.history.insert(
                &self.root,
                "clean_finished",
                self.id,
                json!({
                    "cancelled": cancelled,
                    "free_bytes_before": report.free_bytes_before,
                    "free_bytes_after": report.free_bytes_after,
                    "removed": report.removed_count(),
                    "targets": report.results.len(),
                }),
            );
        }
    }
}

pub fn summary() -> Result<String, String> {
    summary_at(&file_path()?)
}

fn summary_at(path: &Path) -> Result<String, String> {
    if !path.exists() {
        return Ok(format!("No cleanup history yet. Database: {}", path.display()));
    }
    let read = || -> rusqlite::Result<String> {
        let connection =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        let mut output = format!("Database: {}\nAll recorded history, grouped by source and category.\n\nsource\tcategory\tselected\tdeselected\tconfirmed candidates\n", path.display());
        let mut statement = connection.prepare(
            "WITH choices AS (
                SELECT s.source, json_extract(e.payload, '$.candidate.kind') category,
                       json_extract(e.payload, '$.selected') selected, 0 confirmed
                FROM events e JOIN sessions s ON s.id=e.session_id WHERE e.kind='selection_changed'
                UNION ALL
                SELECT s.source, json_extract(c.value, '$.kind'), NULL, 1
                FROM events e JOIN sessions s ON s.id=e.session_id,
                     json_each(e.payload, '$.candidates') c WHERE e.kind='clean_started'
             )
             SELECT source, category, SUM(selected IS 1), SUM(selected IS 0), SUM(confirmed)
             FROM choices GROUP BY source, category ORDER BY SUM(confirmed) DESC, source, category",
        )?;
        for row in statement.query_map([], |row| {
            Ok(format!(
                "{}\t{}\t{}\t{}\t{}\n",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?
            ))
        })? {
            output.push_str(&row?);
        }
        let (runs, finished, removed): (i64, i64, i64) = connection.query_row(
            "SELECT SUM(kind='clean_started'), SUM(kind='clean_finished'),
                    COALESCE(SUM(CASE WHEN kind='clean_finished' THEN json_extract(payload, '$.removed') ELSE 0 END), 0)
             FROM events", [], |row| Ok((row.get::<_, Option<i64>>(0)?.unwrap_or(0), row.get::<_, Option<i64>>(1)?.unwrap_or(0), row.get(2)?)),
        )?;
        output.push_str(&format!("\n{runs} cleanup runs started, {finished} finished, {removed} targets removed.\nSelection counts are explicit changes, not preferences inferred from defaults.\nUnfinished runs may have been interrupted; inspect target_finished events.\n"));
        Ok(output)
    };
    read().map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clean::{self, CleanProgress, Outcome};
    use crate::plan::{Action, Kind, Safety, Target};

    fn candidate(path: &Path) -> Candidate {
        Candidate {
            kind: Kind::BuildOutput,
            safety: Safety::Safe,
            section: crate::plan::Section::Ready,
            ticked: true,
            worktree: None,
            title: "build output".into(),
            detail: "test".into(),
            reason: "regenerable".into(),
            location: 0,
            size: 8192,
            frees: 8192,
            action: Action::DeleteTrees,
            targets: vec![Target { node: 0, path: path.to_path_buf(), frees: 8192 }],
            occupancy_root: None,
        }
    }

    #[test]
    fn decision_list_history_uses_clean_requests_and_actual_target_outcomes() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("history.sqlite3");
        let history = History::open_at(&db, "gui").unwrap();
        let root = Path::new(r"D:\");
        assert_eq!(history.recent_cleanups(5).unwrap(), RecentCleanups::default());
        let mut old = candidate(&root.join("deps"));
        old.kind = Kind::Dependencies;
        old.safety = Safety::Review;
        let mut old = serde_json::to_value(old).unwrap();
        old.as_object_mut().unwrap().remove("section");
        let mut kept = candidate(&root.join("large.bin"));
        kept.kind = Kind::LargeFile;
        kept.safety = Safety::Review;
        kept.section = Section::UsuallyKept(KeptGroup::LargeFiles);
        kept.ticked = false;
        let lost = candidate(&root.join(r"worktrees\checkout\docs"));
        let neighbor = candidate(&root.join(r"worktrees\checkout-2"));
        let cancelled = candidate(&root.join("busy"));
        let chosen = [&kept, &lost, &neighbor, &cancelled];
        history.record(root, "plan_offered", json!({"candidates":[&old, &old, &old]}));
        history.record(root, "selection_changed", json!({"candidate":kept, "selected":true}));
        history.record(root, "clean_requested", json!({
            "origin":"plan", "offered":[&old, &kept, &lost, &neighbor, &cancelled], "candidates":chosen
        }));
        let run = history
            .start_clean(root, &[kept.clone(), lost.clone(), neighbor.clone(), cancelled.clone()]);
        let results: Vec<_> = [
            (&kept, Outcome::Removed),
            (&lost, Outcome::Failed("Access denied".into())),
            (&neighbor, Outcome::Skipped("locked".into())),
            (&cancelled, Outcome::Skipped("cancelled".into())),
        ]
        .into_iter()
        .map(|(item, outcome)| TargetResult { path: item.targets[0].path.clone(), outcome })
        .collect();
        for result in &results {
            run.target(result);
        }
        run.finish(&CleanReport { results, free_bytes_before: 100, free_bytes_after: 300 }, true);

        let other = History::open_at(&db, "cli_clean").unwrap();
        let other_root = Path::new(r"C:\");
        let interrupted = other.start_clean(other_root, &[candidate(&other_root.join("pending"))]);
        let store = history.inner.lock().unwrap();
        store.connection.execute("UPDATE events SET at_ms = id", []).unwrap();
        drop(store);

        let recent = history.recent_cleanups(2).unwrap();
        assert_eq!(recent.since_ms, run.id);
        assert_eq!(recent.total_freed_bytes, 200);
        assert_eq!(
            recent.runs,
            [
                Cleanup {
                    started_ms: interrupted.id.unwrap(),
                    drive: "C:".into(),
                    items: 1,
                    freed_bytes: 0,
                    skipped: 0,
                    failed: 0,
                    stopped: 1,
                    first_skipped: None,
                    first_failed: None,
                    finished_targets: 0,
                    total_targets: 1,
                    interrupted: true,
                },
                Cleanup {
                    started_ms: run.id.unwrap(),
                    drive: "D:".into(),
                    items: 4,
                    freed_bytes: 200,
                    skipped: 1,
                    failed: 1,
                    stopped: 1,
                    first_skipped: Some(CleanupTarget {
                        path: neighbor.targets[0].path.clone(),
                        error: "locked".into(),
                    }),
                    first_failed: Some(CleanupTarget {
                        path: lost.targets[0].path.clone(),
                        error: "Access denied".into(),
                    }),
                    finished_targets: 3,
                    total_targets: 4,
                    interrupted: false,
                },
            ]
        );
        assert_eq!(history.recent_cleanups(1).unwrap().runs.len(), 1);
        assert_eq!(
            history.usually_kept_history().unwrap(),
            BTreeMap::from([
                (KeptGroup::YoungDependencies, KeptHistory { offered: 1, removed: 0 }),
                (KeptGroup::LargeFiles, KeptHistory { offered: 1, removed: 1 }),
            ])
        );
        let failure = history
            .last_failed_or_skipped_under(Path::new(r"d:\WORKTREES\checkout"))
            .unwrap()
            .unwrap();
        assert_eq!(failure.path, lost.targets[0].path);
        assert_eq!(failure.error, "Access denied");
        assert!(failure.at_ms > run.id.unwrap());
    }

    #[test]
    fn deletion_outcomes_survive_restart_and_keep_defaults_separate_from_choices() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let output = directory.path().join("output");
        std::fs::create_dir(&output).unwrap();
        std::fs::write(output.join("app.bin"), vec![0u8; 8192]).unwrap();
        let candidate = candidate(&output);
        let history = History::open_at(&path, "gui").unwrap();
        history.record(
            directory.path(),
            "plan_offered",
            json!({"candidates": [&candidate], "selected": [true]}),
        );
        history.record(
            directory.path(),
            "selection_changed",
            json!({"candidate": candidate, "selected": false}),
        );
        let progress = CleanProgress {
            history: Some(history.start_clean(directory.path(), &[candidate])),
            ..Default::default()
        };
        let report = clean::clean(directory.path(), &[self::candidate(&output)], &progress);
        assert_eq!(report.results[0].outcome, Outcome::Removed);
        assert!(!output.exists());
        assert!(history.error().is_none());
        drop(progress);
        drop(history);
        let summary = summary_at(&path).unwrap();
        assert!(summary.contains("gui\tBuildOutput\t0\t1\t1"), "{summary}");
        assert!(summary.contains("1 cleanup runs started, 1 finished, 1 targets removed"));
        let connection = Connection::open(&path).unwrap();
        let (outcome, run): (String, i64) = connection.query_row(
            "SELECT json_extract(payload, '$.outcome'), run_id FROM events WHERE kind='target_finished'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(outcome, "Removed");
        assert!(run > 0);
        let reopened = History::open_at(&path, "cli_clean").unwrap();
        reopened.record(directory.path(), "dry_run", json!({"candidates": []}));
        assert!(summary_at(&path).unwrap().contains("1 cleanup runs started, 1 finished"));
    }

    #[test]
    fn concurrent_sessions_cancellation_and_interrupted_runs_remain_distinct() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let gui = History::open_at(&path, "gui").unwrap();
        let cli = History::open_at(&path, "cli_clean").unwrap();
        let candidate = candidate(&directory.path().join("keep"));
        std::fs::create_dir(&candidate.targets[0].path).unwrap();
        gui.record(directory.path(), "confirmation_cancelled", json!({"candidates": [&candidate]}));
        let _interrupted = gui.start_clean(directory.path(), &[]);
        let progress = CleanProgress {
            history: Some(cli.start_clean(directory.path(), std::slice::from_ref(&candidate))),
            ..Default::default()
        };
        progress.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        let report = clean::clean(directory.path(), &[candidate], &progress);
        assert!(matches!(report.results[0].outcome, Outcome::Skipped(_)));
        assert!(directory.path().join("keep").exists());
        let summary = summary_at(&path).unwrap();
        assert!(summary.contains("2 cleanup runs started, 1 finished, 0 targets removed"));
        let store = cli.inner.lock().unwrap();
        let cancelled: bool = store.connection.query_row(
            "SELECT json_extract(payload, '$.cancelled') FROM events WHERE kind='clean_finished'",
            [], |row| row.get(0),
        ).unwrap();
        assert!(cancelled);
    }

    #[test]
    fn write_failures_are_exposed_and_future_schemas_are_preserved() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        let history = History::open_at(&path, "gui").unwrap();
        history.inner.lock().unwrap().connection.execute_batch("PRAGMA query_only=ON").unwrap();
        assert!(history.record(directory.path(), "plan_offered", json!({})).is_none());
        assert!(history.error().unwrap().contains("could not be saved"));
        drop(history);
        let connection = Connection::open(&path).unwrap();
        connection.pragma_update(None, "user_version", 99).unwrap();
        assert!(History::open_at(&path, "gui").is_err());
        let version: i64 =
            connection.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap();
        assert_eq!(version, 99);
    }
}
