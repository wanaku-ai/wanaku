//! Revision counters and records share the same commit.
use super::{RecordTable, RedbStore, db_error, sync_records};
use redb::{ReadableTable, TableDefinition, WriteTransaction};
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use wanaku_types::persistence::PersistenceError;
use wanaku_types::revision::{RevisionRecord, RevisionSnapshot};

const POLICY: RecordTable = TableDefinition::new("policy.revisions");
const EVALUATOR: RecordTable = TableDefinition::new("evaluator.revisions");
const PLUGINS: RecordTable = TableDefinition::new("plugins.config");

pub(super) fn initialize(txn: &WriteTransaction) -> Result<(), PersistenceError> {
    for table in [POLICY, EVALUATOR, PLUGINS] {
        txn.open_table(table).map_err(db_error)?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum RevisionStream {
    Policy,
    Evaluator,
}

impl RevisionStream {
    const fn table(self) -> RecordTable {
        match self {
            Self::Policy => POLICY,
            Self::Evaluator => EVALUATOR,
        }
    }
}

impl RedbStore {
    // The offline importer writes both cursors, including for empty streams.
    pub(super) fn has_governance_cursor(&self) -> Result<bool, PersistenceError> {
        let txn = self.begin_read()?;
        for stream in [POLICY, EVALUATOR] {
            let table = txn.open_table(stream).map_err(db_error)?;
            if table.get("cursor").map_err(db_error)?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn save_revisions<R: RevisionRecord + Serialize>(
        &self,
        stream: RevisionStream,
        snapshot: &RevisionSnapshot<R>,
    ) -> Result<(), PersistenceError> {
        let txn = self.begin_write()?;
        let mut rows = Vec::with_capacity(snapshot.revisions.len() + 1);
        rows.push((
            "cursor".to_owned(),
            serde_json::to_value((snapshot.active_id, snapshot.next_id))?,
        ));
        for revision in &snapshot.revisions {
            rows.push((
                format!("{:020}", revision.metadata().id),
                serde_json::to_value(revision)?,
            ));
        }
        sync_records(&txn, stream.table(), &rows, |row| row.0.clone())?;
        txn.commit().map_err(db_error)
    }

    pub fn load_revisions<R: RevisionRecord + DeserializeOwned>(
        &self,
        stream: RevisionStream,
    ) -> Result<RevisionSnapshot<R>, PersistenceError> {
        let txn = self.begin_read()?;
        let table = txn.open_table(stream.table()).map_err(db_error)?;
        let mut snapshot = RevisionSnapshot::default();
        let mut cursor = false;
        for row in table.iter().map_err(db_error)? {
            let (key, value) = row.map_err(db_error)?;
            let (id, record): (String, serde_json::Value) = serde_json::from_slice(value.value())?;
            if id != key.value() {
                return Err(db_error("revision key mismatch"));
            }
            if id == "cursor" {
                (snapshot.active_id, snapshot.next_id) = serde_json::from_value(record)?;
                cursor = true;
            } else {
                let revision: R = serde_json::from_value(record)?;
                if id != format!("{:020}", revision.metadata().id) {
                    return Err(db_error("invalid revision id"));
                }
                snapshot.revisions.push(revision);
            }
        }
        if (!snapshot.revisions.is_empty() && !cursor)
            || snapshot
                .active_id
                .is_some_and(|id| !snapshot.revisions.iter().any(|r| r.metadata().id == id))
        {
            return Err(db_error("invalid revision cursor"));
        }
        Ok(snapshot)
    }

    pub fn save_plugins<T: Serialize>(
        &self,
        plugins: &HashMap<String, T>,
    ) -> Result<(), PersistenceError> {
        let txn = self.begin_write()?;
        let rows: Vec<_> = plugins.iter().collect();
        sync_records(&txn, PLUGINS, &rows, |row| row.0.clone())?;
        txn.commit().map_err(db_error)
    }

    pub fn load_plugins<T: DeserializeOwned>(
        &self,
    ) -> Result<HashMap<String, T>, PersistenceError> {
        let rows: Vec<(String, T)> = super::read_records(&self.begin_read()?, PLUGINS)?;
        Ok(rows.into_iter().collect())
    }
}
