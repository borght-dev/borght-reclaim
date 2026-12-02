//! Which T3 Code thread a worktree belongs to, read from T3 Code's own state database.
//! That schema is T3 Code's internal one and can change with any release, so every failure
//! means "unknown" and never stops a plan.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Thread {
    pub id: String,
    pub title: String,
    /// Not settled, archived or deleted: its work may not be finished.
    pub open: bool,
}

/// The thread each worktree belongs to: the one the user started, also when a subagent made
/// the worktree. When several threads used a worktree, an open one wins, then the latest.
pub fn threads_for(worktrees: &[&Path]) -> HashMap<PathBuf, Thread> {
    let Some(database) = state_database() else {
        return HashMap::new();
    };
    threads_in(&database, worktrees).unwrap_or_default()
}

fn state_database() -> Option<PathBuf> {
    let profile = PathBuf::from(std::env::var_os("USERPROFILE")?);
    Some(profile.join(r".t3\userdata\statev2.sqlite")).filter(|path| path.exists())
}

fn threads_in(database: &Path, worktrees: &[&Path]) -> rusqlite::Result<HashMap<PathBuf, Thread>> {
    let connection = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_millis(500))?;
    // The WHERE expression repeats T3 Code's own index on the normalized worktree path.
    let mut statement = connection.prepare(
        r"SELECT root.thread_id, root.title,
                 root.archived_at IS NULL AND root.deleted_at IS NULL
                     AND json_extract(root.payload_json, '$.settledAt') IS NULL AS open
          FROM orchestration_v2_projection_threads AS used
          JOIN orchestration_v2_projection_threads AS root
            ON root.thread_id = COALESCE(
                json_extract(used.payload_json, '$.lineage.rootThreadId'), used.thread_id)
          WHERE (CASE WHEN json_valid(used.payload_json)
                 THEN lower(rtrim(replace(trim(json_extract(used.payload_json, '$.worktreePath')),
                                          '\', '/'), '/')) END) = ?1
            AND used.deleted_at IS NULL
          ORDER BY open DESC, root.updated_at DESC
          LIMIT 1",
    )?;
    let mut threads = HashMap::new();
    for &worktree in worktrees {
        let found = statement.query_row([path_key(worktree)], |row| {
            Ok(Thread { id: row.get(0)?, title: row.get(1)?, open: row.get(2)? })
        });
        match found {
            Ok(thread) => {
                threads.insert(worktree.to_path_buf(), thread);
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(threads)
}

/// The form T3 Code indexes worktree paths in: lower case, forward slashes, no trailing slash.
fn path_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    text.trim().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database(rows: &[(&str, &str, &str, Option<&str>, serde_json::Value)]) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let connection = Connection::open(directory.path().join("state.sqlite")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE orchestration_v2_projection_threads (
                    thread_id TEXT PRIMARY KEY, title TEXT NOT NULL, updated_at TEXT NOT NULL,
                    archived_at TEXT, deleted_at TEXT, payload_json TEXT NOT NULL)",
            )
            .unwrap();
        for (id, title, updated, archived, payload) in rows {
            connection
                .execute(
                    "INSERT INTO orchestration_v2_projection_threads VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
                    rusqlite::params![id, title, updated, archived, payload.to_string()],
                )
                .unwrap();
        }
        directory
    }

    #[test]
    fn worktrees_resolve_to_the_thread_the_user_started() {
        let directory = database(&[
            ("parent", "Port the mail tool", "2026-12-01", None, serde_json::json!({})),
            (
                "subagent",
                "Map the mail infra",
                "2026-12-02",
                None,
                serde_json::json!({
                    "worktreePath": r"D:\Worktrees\FSP\t3-11c67263\",
                    "lineage": {"rootThreadId": "parent"},
                    "settledAt": "2026-12-02",
                }),
            ),
            (
                "done",
                "Check work item 6428",
                "2026-11-12",
                None,
                serde_json::json!({"worktreePath": r"D:\worktrees\FSP\t3-ea0a8606", "settledAt": "2026-11-12"}),
            ),
            (
                "shelved",
                "Archived idea",
                "2026-11-20",
                Some("2026-11-21"),
                serde_json::json!({"worktreePath": "D:/worktrees/FSP/t3-archived"}),
            ),
        ]);
        let made_by_subagent = Path::new(r"\\?\D:\worktrees\fsp\T3-11C67263");
        let settled = Path::new(r"D:\worktrees\FSP\t3-ea0a8606");
        let archived = Path::new(r"D:\worktrees\FSP\t3-archived");
        let unknown = Path::new(r"D:\FSP-Horizon\.worktrees\worktree3");

        let threads = threads_in(
            &directory.path().join("state.sqlite"),
            &[made_by_subagent, settled, archived, unknown],
        )
        .unwrap();

        let thread = |path: &Path| threads.get(path).map(|t| (t.title.as_str(), t.open));
        assert_eq!(thread(made_by_subagent), Some(("Port the mail tool", true)));
        assert_eq!(thread(settled), Some(("Check work item 6428", false)));
        assert_eq!(thread(archived), Some(("Archived idea", false)));
        assert_eq!(thread(unknown), None);
    }

    #[test]
    fn a_missing_or_foreign_database_means_no_threads() {
        let directory = tempfile::tempdir().unwrap();
        let worktree = Path::new(r"D:\worktrees\x");
        assert!(threads_in(&directory.path().join("absent.sqlite"), &[worktree]).is_err());
        let foreign = directory.path().join("foreign.sqlite");
        Connection::open(&foreign).unwrap().execute_batch("CREATE TABLE other (x)").unwrap();
        assert!(threads_in(&foreign, &[worktree]).is_err());
    }
}
