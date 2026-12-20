//! Durable state for one continuous change-feed backlog incident per administrator.
//! Never include an upstream address key in the notification or its receipt.
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::error::StorageResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    Stalled,
    Overdue,
    Critical,
    Cleared,
}

pub(crate) fn init(conn: &Connection) -> StorageResult<()> {
    crate::sqlite::ensure_column_exists(
        conn,
        "bot_change_inbox",
        "enqueued_at",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    crate::sqlite::ensure_column_exists(
        conn,
        "bot_change_inbox",
        "progress_at",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    crate::sqlite::ensure_column_exists(
        conn,
        "bot_change_inbox",
        "critical",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    conn.execute(
        "UPDATE bot_change_inbox SET enqueued_at=unixepoch()*1000 WHERE enqueued_at<=0",
        [],
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_feed_fault(scope TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS queue_alerts (
        scope TEXT NOT NULL, recipient TEXT NOT NULL,
        active INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(scope, recipient)
    );",
    )?;
    Ok(())
}

pub fn claim(
    conn: &mut Connection,
    scope: &str,
    recipient: &str,
    now: i64,
) -> StorageResult<Option<Notice>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (active, retry_at) = tx
        .query_row(
            "SELECT active,retry_at FROM queue_alerts WHERE scope=?1 AND recipient=?2",
            params![scope, recipient],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?
        .unwrap_or_default();
    if retry_at > now {
        return Ok(None);
    }
    // A retry or a new lease is not progress. Count elapsed time even during a lease.
    let (critical, overdue, stalled): (bool,bool,bool) = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM queue_feed_fault WHERE scope=?1)
             OR EXISTS(SELECT 1 FROM bot_change_inbox WHERE scope=?1 AND critical<>0),
            EXISTS(SELECT 1 FROM bot_change_inbox WHERE scope=?1 AND enqueued_at<=?2),
            EXISTS(SELECT 1 FROM bot_change_inbox WHERE scope=?1 AND max(enqueued_at,progress_at)<=?3)",
        params![scope, now-600_000, now-180_000],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?;
    let notice = match (active, critical, overdue, stalled) {
        (false, true, _, _) => Notice::Critical,
        (false, _, true, _) => Notice::Overdue,
        (false, _, _, true) => Notice::Stalled,
        (true, false, false, false) => Notice::Cleared,
        _ => return Ok(None),
    };
    // Reserve the transition before network I/O. Only a definite rejection can re-arm it.
    tx.execute(
        "INSERT INTO queue_alerts(scope,recipient,active,retry_at) VALUES(?1,?2,?3,0)
        ON CONFLICT(scope,recipient) DO UPDATE SET active=excluded.active, retry_at=0",
        params![scope, recipient, !active],
    )?;
    tx.commit()?;
    Ok(Some(notice))
}

pub fn rejected(
    conn: &Connection,
    scope: &str,
    recipient: &str,
    notice: Notice,
    retry_at: i64,
) -> StorageResult<()> {
    let previous = notice == Notice::Cleared;
    conn.execute("UPDATE queue_alerts SET active=?3, retry_at=?4 WHERE scope=?1 AND recipient=?2 AND active<>?3",
        params![scope,recipient,previous,retry_at])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn backlog_is_scoped_and_recovers_once_across_restart(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("test.db");
        let store = crate::BotDataApiStateStore::new();
        store.initialize_change_feed(&path).await?;
        let mut db = Connection::open(&path)?;
        db.execute("INSERT INTO bot_change_inbox(scope,kind,target,version,attempts,enqueued_at) VALUES('scope','region','area',1,11,1000)",[])?;
        assert_eq!(claim(&mut db, "scope", "a", 180_999)?, None);
        db.execute(
            "UPDATE bot_change_inbox SET progress_at=180000,attempts=12",
            [],
        )?;
        assert_eq!(claim(&mut db, "scope", "a", 181_000)?, None);
        assert_eq!(claim(&mut db, "other", "a", 360_000)?, None);
        let notice = Notice::Stalled;
        assert_eq!(claim(&mut db, "scope", "a", 360_000)?, Some(notice));
        rejected(&db, "scope", "a", notice, 361_000)?;
        assert_eq!(claim(&mut db, "scope", "a", 360_999)?, None);
        assert_eq!(claim(&mut db, "scope", "a", 361_000)?, Some(notice));
        drop(db);
        let mut db = Connection::open(&path)?;
        assert_eq!(claim(&mut db, "scope", "a", 361_100)?, None);
        db.execute(
            "UPDATE bot_change_inbox SET progress_at=362000,lease='running',ready_at=800000",
            [],
        )?;
        assert_eq!(
            claim(&mut db, "scope", "a", 362_000)?,
            Some(Notice::Cleared)
        );
        assert_eq!(claim(&mut db, "scope", "a", 362_010)?, None);
        db.execute("UPDATE bot_change_inbox SET progress_at=600000", [])?;
        assert_eq!(
            claim(&mut db, "scope", "a", 601_000)?,
            Some(Notice::Overdue)
        );
        db.execute("DELETE FROM bot_change_inbox", [])?;
        assert_eq!(
            claim(&mut db, "scope", "a", 602_000)?,
            Some(Notice::Cleared)
        );
        db.execute("INSERT INTO queue_feed_fault VALUES('scope')", [])?;
        assert_eq!(
            claim(&mut db, "scope", "a", 603_000)?,
            Some(Notice::Critical)
        );
        db.execute("DELETE FROM queue_feed_fault", [])?;
        assert_eq!(
            claim(&mut db, "scope", "a", 604_000)?,
            Some(Notice::Cleared)
        );
        Ok(())
    }
}
