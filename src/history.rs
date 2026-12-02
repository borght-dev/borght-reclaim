use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::json;

use crate::clean::{CleanReport, TargetResult};
use crate::plan::Candidate;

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
