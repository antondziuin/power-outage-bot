//! Per-attempt timings. The analytics rows carry no Telegram IDs, chat IDs or addresses.
use dtek_core::models::{SetupAttempt, SetupSessionState};
use rusqlite::{params, Connection, Transaction};

use crate::error::StorageResult;

pub(crate) fn init(db: &Connection) -> StorageResult<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS setup_attempts (
           id TEXT PRIMARY KEY, route TEXT NOT NULL,
           started_ms INTEGER NOT NULL, outcome TEXT NOT NULL,
           saved_ms INTEGER, waiting_ms INTEGER, ready_ms INTEGER, accepted_ms INTEGER
         );
         CREATE INDEX IF NOT EXISTS ix_setup_attempts_open
            ON setup_attempts(id) WHERE outcome='open';
         CREATE INDEX IF NOT EXISTS ix_setup_attempts_started ON setup_attempts(started_ms);",
    )?;
    Ok(())
}

pub(crate) fn open_session(
    tx: &Transaction<'_>,
    key: &str,
    session: &SetupSessionState,
) -> StorageResult<()> {
    let mut attempt = session.setup_attempt.clone();
    if let Some(a) = attempt.as_mut() {
        a.via(session);
        tx.execute(
            "INSERT INTO setup_attempts(id, route, started_ms, outcome) VALUES(?1,?2,?3,'open')
             ON CONFLICT(id) DO UPDATE SET route=excluded.route WHERE outcome='open'",
            params![a.id, a.route, a.started_ms],
        )?;
    }
    tx.execute(
        "UPDATE setup_sessions SET setup_attempt_id=?1 WHERE session_key=?2",
        params![attempt.as_ref().map(|a| &a.id), key],
    )?;
    Ok(())
}

pub(crate) fn saved(
    tx: &Transaction<'_>,
    subscription: &str,
    attempt: &SetupAttempt,
    now_ms: i64,
) -> StorageResult<()> {
    tx.execute(
        "INSERT INTO setup_attempts(id,route,started_ms,outcome,saved_ms)
         VALUES(?1,?2,?3,?4,MAX(?3,?5))
         ON CONFLICT(id) DO UPDATE SET route=excluded.route,
            outcome=excluded.outcome, saved_ms=excluded.saved_ms WHERE outcome='open'",
        params![
            attempt.id,
            attempt.route,
            attempt.started_ms,
            if attempt.edited { "edit" } else { "new" },
            now_ms
        ],
    )?;
    tx.execute(
        "UPDATE subscriptions SET setup_attempt_id=?1 WHERE subscription_id=?2
        AND setup_attempt_id IS NOT ?1",
        params![attempt.id, subscription],
    )?;
    Ok(())
}

pub(crate) fn close_unused(tx: &Transaction<'_>) -> StorageResult<()> {
    // Only after subscriptions and sessions have both been synced in this transaction.
    tx.execute(
        "UPDATE setup_attempts SET outcome='closed' WHERE outcome='open'
        AND NOT EXISTS (SELECT 1 FROM setup_sessions WHERE setup_attempt_id=setup_attempts.id)",
        [],
    )?;
    Ok(())
}

pub(crate) fn read(
    row: &rusqlite::Row<'_>,
    start: usize,
) -> rusqlite::Result<Option<SetupAttempt>> {
    let Some(id) = row.get::<_, Option<String>>(start)? else {
        return Ok(None);
    };
    Ok(Some(SetupAttempt {
        id,
        started_ms: row.get(start + 1)?,
        route: row.get(start + 2)?,
        edited: row.get::<_, String>(start + 3)? == "edit",
        recorded: Default::default(),
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    Waiting,
    Ready,
    Accepted,
    Check,
}

pub fn progress(db: &Connection, id: &str, stage: Progress, at_ms: i64) -> rusqlite::Result<()> {
    let sql = match stage {
        Progress::Waiting => {
            "UPDATE setup_attempts SET waiting_ms=MAX(saved_ms,?2)
            WHERE id=?1 AND waiting_ms IS NULL AND ready_ms IS NULL AND saved_ms IS NOT NULL"
        }
        Progress::Ready => {
            "UPDATE setup_attempts SET ready_ms=MAX(saved_ms,?2)
            WHERE id=?1 AND ready_ms IS NULL AND saved_ms IS NOT NULL"
        }
        Progress::Accepted => {
            "UPDATE setup_attempts SET accepted_ms=MAX(ready_ms,?2)
            WHERE id=?1 AND accepted_ms IS NULL AND ready_ms IS NOT NULL"
        }
        Progress::Check => {
            "INSERT OR IGNORE INTO setup_attempts(id,route,started_ms,outcome)
            VALUES(?1,'manual',?2,'check')"
        }
    };
    db.execute(sql, params![id, at_ms])?;
    Ok(())
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct SetupTotals {
    pub started: i64,
    pub created: i64,
    pub edited: i64,
    pub closed: i64,
    pub checks: i64,
    pub waiting: i64,
    pub ready: i64,
    pub accepted: i64,
    pub save_secs: Option<i64>,
    pub ready_secs: Option<i64>,
    pub accepted_secs: Option<i64>,
}

pub fn totals(db: &Connection, since_ms: i64) -> rusqlite::Result<SetupTotals> {
    db.query_row(
        "SELECT COUNT(*) FILTER (WHERE outcome!='check'),
            COUNT(*) FILTER (WHERE outcome='new'), COUNT(*) FILTER (WHERE outcome='edit'),
            COUNT(*) FILTER (WHERE outcome='closed'), COUNT(*) FILTER (WHERE outcome='check'),
            COUNT(*) FILTER (WHERE waiting_ms IS NOT NULL AND ready_ms IS NULL
                AND EXISTS (SELECT 1 FROM subscriptions s WHERE s.setup_attempt_id=setup_attempts.id AND s.enabled=1)),
            COUNT(ready_ms), COUNT(accepted_ms),
            CAST(AVG(saved_ms-started_ms)/1000 AS INTEGER),
            CAST(AVG(ready_ms-started_ms)/1000 AS INTEGER),
            CAST(AVG(accepted_ms-started_ms)/1000 AS INTEGER)
         FROM setup_attempts WHERE started_ms>=?1", [since_ms],
        |row| Ok(SetupTotals{
            started:row.get(0)?,created:row.get(1)?,edited:row.get(2)?,closed:row.get(3)?,checks:row.get(4)?,
            waiting:row.get(5)?,ready:row.get(6)?,accepted:row.get(7)?,
            save_secs:row.get(8)?,ready_secs:row.get(9)?,accepted_secs:row.get(10)?,
        })
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BotStateSqliteStore;
    use dtek_core::models::{BotPersistentState, ChannelSubscriptionState};
    use uuid::Uuid;

    fn attempt(started_ms: i64) -> SetupAttempt {
        SetupAttempt {
            id: Uuid::new_v4().simple().to_string(),
            started_ms,
            route: "chat".into(),
            edited: false,
            recorded: Default::default(),
        }
    }

    #[tokio::test]
    async fn setup_timing_survives_restart_and_cannot_double_count(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("trace.db");
        let store = BotStateSqliteStore::new();
        let mut state = BotPersistentState::default();
        let base = chrono::Utc::now().timestamp_millis() - 1000;
        let mut a = attempt(base);
        let b = attempt(base);
        for (uid, trace) in [(11, a.clone()), (12, b)] {
            state.setup_sessions.insert(
                uid.to_string(),
                SetupSessionState {
                    user_id: uid,
                    chat_id: uid,
                    setup_attempt: Some(trace),
                    ..Default::default()
                },
            );
        }
        store.save_state(&path, &state, None).await?;
        let store = BotStateSqliteStore::new();
        let mut state = store.try_load_state(&path).await?.ok_or("state absent")?;
        assert_eq!(
            state.setup_sessions["11"]
                .setup_attempt
                .as_ref()
                .map(|x| &x.id),
            Some(&a.id)
        );
        state.setup_sessions.clear();
        a.route = "group".into();
        state.subscriptions.insert(
            "first".into(),
            ChannelSubscriptionState {
                subscription_id: "first".into(),
                owner_user_id: 11,
                channel_chat_id: "11".into(),
                enabled: true,
                setup_attempt: Some(a.clone()),
                ..Default::default()
            },
        );
        store.save_state(&path, &state, None).await?;
        let db = Connection::open(&path)?;
        let saved: i64 = db.query_row(
            "SELECT saved_ms FROM setup_attempts WHERE id=?1 AND route='group'",
            [&a.id],
            |r| r.get(0),
        )?;
        progress(&db, &a.id, Progress::Waiting, saved)?;
        progress(&db, &a.id, Progress::Accepted, saved)?;
        let t = totals(&db, 0)?;
        assert_eq!(
            (t.started, t.created, t.closed, t.waiting, t.accepted),
            (2, 1, 1, 1, 0)
        );
        let store = BotStateSqliteStore::new();
        let mut restored = store
            .try_load_state(&path)
            .await?
            .ok_or("saved state absent")?;
        assert_eq!(
            restored.subscriptions["first"]
                .setup_attempt
                .as_ref()
                .map(|x| &x.id),
            Some(&a.id)
        );
        for offset in [5000, 19000] {
            progress(&db, &a.id, Progress::Ready, saved + offset)?;
            progress(&db, &a.id, Progress::Accepted, saved + offset + 3000)?;
            progress(&db, "once", Progress::Check, saved + offset)?;
        }
        let t = totals(&db, 0)?;
        assert_eq!((t.ready, t.accepted, t.waiting, t.checks), (1, 1, 0, 1));
        assert_eq!(t.accepted_secs, Some((saved - base + 8000) / 1000));
        let mut edit = attempt(saved + 200);
        edit.edited = true;
        restored
            .subscriptions
            .get_mut("first")
            .ok_or("missing publication")?
            .setup_attempt = Some(edit);
        store.save_state(&path, &restored, None).await?;
        store.save_state(&path, &restored, None).await?;
        let t = totals(&db, 0)?;
        assert_eq!((t.created, t.edited, t.accepted), (1, 1, 1));
        Ok(())
    }
}
