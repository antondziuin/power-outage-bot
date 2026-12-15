//! Durable state for one continuous change-feed backlog incident per administrator.
//! Never include an upstream address key in the notification or its receipt.
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::error::StorageResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    Backlog(i64),
    Cleared,
}

pub(crate) fn init(conn: &Connection) -> StorageResult<()> {
    crate::sqlite::ensure_column_exists(
        conn,
        "bot_change_inbox",
        "enqueued_at",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS queue_alerts (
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
    let (attempts, stalled) = tx.query_row(
        "SELECT COALESCE(MAX(attempts),0),COALESCE(MAX(CASE WHEN lease IS NULL OR ready_at<=?2 THEN attempts ELSE 0 END),0)
         FROM bot_change_inbox WHERE scope=?1 AND attempts>10",
        params![scope,now],|r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?))
    )?;
    let notice = if !active && stalled > 10 {
        Notice::Backlog(stalled)
    } else if active && attempts == 0 {
        Notice::Cleared
    } else {
        return Ok(None);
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
        db.execute("INSERT INTO bot_change_inbox(scope,kind,target,version,attempts) VALUES('scope','region','area',1,11)",[])?;
        assert_eq!(claim(&mut db, "other", "a", 0)?, None);
        let notice = Notice::Backlog(11);
        assert_eq!(claim(&mut db, "scope", "a", 0)?, Some(notice));
        rejected(&db, "scope", "a", notice, 100)?;
        assert_eq!(claim(&mut db, "scope", "a", 99)?, None);
        assert_eq!(claim(&mut db, "scope", "a", 100)?, Some(notice));
        drop(db);
        let mut db = Connection::open(&path)?;
        assert_eq!(claim(&mut db, "scope", "a", 150)?, None);
        db.execute(
            "UPDATE bot_change_inbox SET lease='running', ready_at=300",
            [],
        )?;
        assert_eq!(claim(&mut db, "scope", "a", 160)?, None);
        db.execute("DELETE FROM bot_change_inbox WHERE scope='scope'", [])?;
        assert_eq!(claim(&mut db, "scope", "a", 180)?, Some(Notice::Cleared));
        assert_eq!(claim(&mut db, "scope", "a", 200)?, None);
        assert_eq!(claim(&mut db, "scope", "b", 200)?, None);
        Ok(())
    }
}
