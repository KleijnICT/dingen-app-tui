//! The local replica: records, the queue of unsent changes and the cursor, in
//! one SQLite file, and the client algorithm of the sync protocol
//! (protocol.md, section 8).
//!
//! A replica belongs to one user on one server. Keep a file per user.
//!
//! A replica can also be a local profile (spec/standalone.md §2.2): no
//! server, no session and no cursor. Its edits are applied to the records
//! with their timestamps as always, but not queued, and it never syncs.

use crate::actions::Write;
use crate::api::{ApiError, Transport};
use crate::hlc::Clock;
use crate::misc::{merge_cursor, Cursor};
use crate::model::{Account, Obj};
use crate::record::{Change, Record};
use crate::{entities, ids};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

/// The most changes one push may carry.
const PUSH_BATCH: usize = 1000;

#[derive(Debug)]
pub enum ReplicaError {
    Storage(rusqlite::Error),
    Api(ApiError),
    /// The server refused a batch as malformed; it is not sent again unchanged.
    InvalidBatch(Value),
    /// A local profile has no server to sync with (spec/standalone.md §2.2).
    NoServer,
    /// Only a new, empty replica can become a local profile; one with
    /// records or a cursor belongs to an account.
    NotEmpty,
    /// Asked of a replica that belongs to an account, not a local profile.
    NotLocal,
}

impl std::fmt::Display for ReplicaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReplicaError::Storage(e) => write!(f, "local storage: {e}"),
            ReplicaError::Api(e) => write!(f, "{e}"),
            ReplicaError::InvalidBatch(_) => write!(f, "the server refused the changes as malformed"),
            ReplicaError::NoServer => write!(f, "this profile has no server"),
            ReplicaError::NotEmpty => write!(f, "the replica already holds an account's data"),
            ReplicaError::NotLocal => write!(f, "this replica belongs to an account on a server"),
        }
    }
}

impl std::error::Error for ReplicaError {}

impl From<rusqlite::Error> for ReplicaError {
    fn from(e: rusqlite::Error) -> Self {
        ReplicaError::Storage(e)
    }
}

impl From<ApiError> for ReplicaError {
    fn from(e: ApiError) -> Self {
        ReplicaError::Api(e)
    }
}

type Result<T> = std::result::Result<T, ReplicaError>;

/// What a sync round did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncReport {
    pub pushed: usize,
    /// Changes the server will never accept; they were dropped from the queue.
    pub refused: Vec<String>,
    /// Did the pull change anything in the replica?
    pub changed: bool,
}

/// A profile without a server (spec/standalone.md §2.2): both ids are
/// ULIDs made on the device. The user id names the profile and is never
/// written into an entity or sent; the space id is the `spaceId` of every
/// record, in place of the personal space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalProfile {
    pub user_id: String,
    pub space_id: String,
}

impl LocalProfile {
    /// New ids, made on this device.
    pub fn new() -> LocalProfile {
        LocalProfile {
            user_id: ids::ulid(),
            space_id: ids::ulid(),
        }
    }
}

impl Default for LocalProfile {
    fn default() -> Self {
        Self::new()
    }
}

/// What a copy took (spec/standalone.md §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyReport {
    /// Records kept, tombstones included.
    pub kept: usize,
    /// Records of spaces the user does not own.
    pub left_out: usize,
    /// Changes had not reached the server: they are in the copy only.
    pub unsent: bool,
}

/// The server and user a copy came from (spec/standalone.md §7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedBefore {
    pub server: String,
    pub user_id: String,
}

pub struct Replica {
    db: Connection,
    clock: Clock,
    local: Option<LocalProfile>,
}

fn local_of(db: &Connection) -> rusqlite::Result<Option<LocalProfile>> {
    Ok(
        match (get_meta(db, "localUserId")?, get_meta(db, "localSpaceId")?) {
            (Some(user_id), Some(space_id)) => Some(LocalProfile { user_id, space_id }),
            _ => None,
        },
    )
}

fn json_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
}

fn get_record(
    tx: &Connection,
    entity_type: &str,
    id: &str,
) -> rusqlite::Result<Option<(Record, Option<String>)>> {
    tx.query_row(
        "SELECT data, field_ts, space_id FROM records WHERE entity_type = ?1 AND id = ?2",
        params![entity_type, id],
        |row| {
            let data: String = row.get(0)?;
            let field_ts: String = row.get(1)?;
            Ok((
                Record {
                    entity_type: entity_type.to_string(),
                    id: id.to_string(),
                    data: serde_json::from_str(&data).unwrap_or_default(),
                    field_ts: serde_json::from_str(&field_ts).unwrap_or_default(),
                },
                row.get(2)?,
            ))
        },
    )
    .optional()
}

fn put_record(tx: &Connection, record: &Record, space_id: Option<&str>) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO records (entity_type, id, space_id, data, field_ts) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (entity_type, id) DO UPDATE SET space_id = ?3, data = ?4, field_ts = ?5",
        params![
            record.entity_type,
            record.id,
            space_id,
            json_text(&record.data),
            json_text(&record.field_ts)
        ],
    )?;
    Ok(())
}

fn re_ids_key(server: &str, user_id: &str) -> String {
    format!("{} {user_id}", crate::api::normalize_server(server))
}

fn get_meta(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| row.get(0))
        .optional()
}

fn set_meta(db: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = ?2",
        params![key, value],
    )?;
    Ok(())
}

fn queued(db: &Connection, limit: usize) -> rusqlite::Result<Vec<Change>> {
    let mut statement = db.prepare("SELECT change FROM queue ORDER BY seq LIMIT ?1")?;
    let rows = statement.query_map([limit as i64], |row| row.get::<_, String>(0))?;
    Ok(rows
        .filter_map(|text| serde_json::from_str(&text.ok()?).ok())
        .collect())
}

fn records_of(value: Option<&Value>) -> Vec<Record> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| serde_json::from_value::<Record>(r.clone()).ok())
        .filter(|r| entities::is_known_type(&r.entity_type))
        .collect()
}

impl Replica {
    /// Opens the replica in a file, or makes a new one, and prepares the clock
    /// (start-up, section 8.2).
    pub fn open(path: &Path) -> Result<Replica> {
        Self::start(Connection::open(path)?)
    }

    /// A replica that lives in memory, for tests.
    pub fn in_memory() -> Result<Replica> {
        Self::start(Connection::open_in_memory()?)
    }

    fn start(db: Connection) -> Result<Replica> {
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS records (
               entity_type TEXT NOT NULL, id TEXT NOT NULL, space_id TEXT,
               data TEXT NOT NULL, field_ts TEXT NOT NULL,
               PRIMARY KEY (entity_type, id));
             CREATE TABLE IF NOT EXISTS queue (
               seq INTEGER PRIMARY KEY AUTOINCREMENT, change_id TEXT NOT NULL UNIQUE,
               entity_type TEXT NOT NULL, entity_id TEXT NOT NULL, change TEXT NOT NULL);",
        )?;
        let client_id = match get_meta(&db, "clientId")? {
            Some(id) => id,
            None => {
                let id = ids::client_id();
                set_meta(&db, "clientId", &id)?;
                id
            }
        };
        // A queued change of a type this client cannot send would be refused
        // and block the queue. (Records of such types are never stored.)
        let known: Vec<String> = crate::model::ENTITY_TYPES
            .iter()
            .map(|t| format!("'{t}'"))
            .collect();
        db.execute(
            &format!("DELETE FROM queue WHERE entity_type NOT IN ({})", known.join(",")),
            [],
        )?;
        db.execute(
            &format!(
                "DELETE FROM records WHERE entity_type NOT IN ({})",
                known.join(",")
            ),
            [],
        )?;

        let mut clock = Clock::new(client_id);
        {
            let mut statement = db.prepare("SELECT field_ts FROM records")?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            for text in rows {
                let stamps: BTreeMap<String, String> = serde_json::from_str(&text?).unwrap_or_default();
                stamps.values().for_each(|ts| clock.receive(ts));
            }
        }
        let local = local_of(&db)?;
        Ok(Replica { db, clock, local })
    }

    /// Makes this new, empty replica a local profile, with a new local user
    /// id and local personal space (spec/standalone.md §2.2). A replica that
    /// already is one keeps its profile. One with records or a cursor
    /// belongs to an account: `NotEmpty`, and nothing changes.
    pub fn make_local(&mut self) -> Result<LocalProfile> {
        self.make_local_with(LocalProfile::new())
    }

    /// As [`Replica::make_local`], with ids made beforehand (an app that
    /// names the replica's file after the local user id).
    pub fn make_local_with(&mut self, profile: LocalProfile) -> Result<LocalProfile> {
        if let Some(profile) = &self.local {
            return Ok(profile.clone());
        }
        let records: i64 = self
            .db
            .query_row("SELECT count(*) FROM records", [], |row| row.get(0))?;
        if records > 0 || self.has_synced()? || self.queue_len()? > 0 {
            return Err(ReplicaError::NotEmpty);
        }
        let tx = self.db.transaction()?;
        set_meta(&tx, "localUserId", &profile.user_id)?;
        set_meta(&tx, "localSpaceId", &profile.space_id)?;
        tx.commit()?;
        self.local = Some(profile.clone());
        Ok(profile)
    }

    /// The local profile, when this replica is one (no server).
    pub fn local_profile(&self) -> Option<&LocalProfile> {
        self.local.as_ref()
    }

    /// Every record with its space, deleted entities (tombstones) included,
    /// per type and id.
    pub fn records(&self) -> Result<Vec<(Record, Option<String>)>> {
        let mut statement = self.db.prepare(
            "SELECT entity_type, id, space_id, data, field_ts FROM records ORDER BY entity_type, id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                Record {
                    entity_type: row.get(0)?,
                    id: row.get(1)?,
                    data: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
                    field_ts: serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default(),
                },
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn client_id(&self) -> &str {
        self.clock.client_id()
    }

    /// Every record that has a space, as the back-up functions take them
    /// (`backup`), per type and id.
    pub fn replica_records(&self) -> Result<Vec<crate::backup::ReplicaRecord>> {
        Ok(self
            .records()?
            .into_iter()
            .filter_map(|(record, space)| {
                Some(crate::backup::ReplicaRecord {
                    entity_type: record.entity_type,
                    id: record.id,
                    space_id: space?,
                    data: record.data,
                    field_ts: record.field_ts,
                })
            })
            .collect())
    }

    /// Where a copy came from (spec/standalone.md §7): the server and user
    /// it was linked to before. `None` for a profile that was always
    /// stand-alone, and for a replica of an account.
    /// The new ids of a copy for one account (spec/standalone.md §5.4):
    /// `<entityType>:<old id>` to the new id, kept in the profile (meta key
    /// `reIds`, by `<server> <userId>`) until the profile goes. Empty when
    /// the copy was never linked to that account.
    pub fn re_ids(&self, server: &str, user_id: &str) -> Result<BTreeMap<String, String>> {
        let all = self.all_re_ids()?;
        Ok(all
            .get(&re_ids_key(server, user_id))
            .and_then(|map| serde_json::from_value(map.clone()).ok())
            .unwrap_or_default())
    }

    /// Keeps the map of [`Replica::re_ids`] for that account; the maps of
    /// other accounts stay.
    pub fn keep_re_ids(&self, server: &str, user_id: &str, map: &BTreeMap<String, String>) -> Result<()> {
        let mut all = self.all_re_ids()?;
        all.insert(re_ids_key(server, user_id), serde_json::json!(map));
        set_meta(&self.db, "reIds", &Value::Object(all).to_string())?;
        Ok(())
    }

    fn all_re_ids(&self) -> Result<serde_json::Map<String, Value>> {
        Ok(get_meta(&self.db, "reIds")?
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default())
    }

    pub fn linked_before(&self) -> Result<Option<LinkedBefore>> {
        Ok(get_meta(&self.db, "linkedBefore")?
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|v| {
                Some(LinkedBefore {
                    server: v.get("server")?.as_str()?.to_string(),
                    user_id: v.get("userId")?.as_str()?.to_string(),
                })
            }))
    }

    /// The spaces the user owns, from `owner` in the spaces of the last pull
    /// (spec/standalone.md §7, step 2), so this works offline. A space
    /// without `owner` (a server before 1.0.0-rc.5) counts as owned when it
    /// is the personal space or the user's level there is `manage`. `None`
    /// when no pull has named the spaces yet.
    pub fn owned_spaces(&self) -> Result<Option<HashSet<String>>> {
        let Some(known) = get_meta(&self.db, "spaces")?
            .and_then(|text| serde_json::from_str::<serde_json::Map<String, Value>>(&text).ok())
        else {
            return Ok(None);
        };
        Ok(Some(
            known
                .into_iter()
                .filter(|(_, v)| match v["owner"].as_bool() {
                    Some(owner) => owner,
                    None => v["kind"] == "personal" || v["level"] == "manage",
                })
                .map(|(id, _)| id)
                .collect(),
        ))
    }

    /// Signing out with a copy (spec/standalone.md §7): makes `target`, a new
    /// and empty replica, a local profile with new ids that remembers
    /// `from`, and copies into its local space the records (with `data`,
    /// `fieldTs` and tombstones) of the spaces the user owns; the rest is
    /// left out. Unsent changes are already in the records; the answer says
    /// whether there were any. This replica is not changed: the caller signs
    /// out and removes it.
    pub fn copy_to_local(&self, target: &mut Replica, from: &LinkedBefore) -> Result<CopyReport> {
        self.copy_to_local_with(target, LocalProfile::new(), from)
    }

    /// As [`Replica::copy_to_local`], with ids made beforehand (an app that
    /// names the copy's file after the local user id).
    pub fn copy_to_local_with(
        &self,
        target: &mut Replica,
        profile: LocalProfile,
        from: &LinkedBefore,
    ) -> Result<CopyReport> {
        if self.local.is_some() {
            return Err(ReplicaError::NotEmpty);
        }
        let profile = target.make_local_with(profile)?;
        let owned = self.owned_spaces()?;
        let mut kept = 0;
        let mut left_out = 0;
        let tx = target.db.transaction()?;
        for (record, space) in self.records()? {
            // A record without a space lives in the personal space. Without
            // known spaces (no pull since this version) everything is kept.
            let keep = match (&owned, &space) {
                (Some(owned), Some(space)) => owned.contains(space),
                _ => true,
            };
            if !keep {
                left_out += 1;
                continue;
            }
            for ts in record.field_ts.values() {
                target.clock.receive(ts);
            }
            put_record(&tx, &record, Some(&profile.space_id))?;
            kept += 1;
        }
        let linked = serde_json::json!({ "server": from.server, "userId": from.user_id });
        set_meta(&tx, "linkedBefore", &linked.to_string())?;
        tx.commit()?;
        Ok(CopyReport {
            kept,
            left_out,
            unsent: self.queue_len()? > 0,
        })
    }

    /// The back-up file of a local profile (spec/standalone.md §4.1): one
    /// personal space, the local one. A replica of an account answers
    /// `NotLocal`; its server exports it (`GET /api/export`).
    pub fn export_local(&self, app_version: &str, exported_at: &str) -> Result<crate::backup::ExportFile> {
        let options = self.local_options(app_version, exported_at)?;
        Ok(crate::backup::export_file(&self.replica_records()?, &options))
    }

    /// The file that links this local profile to an account (§5.3, step 4):
    /// with tombstones when it was linked before.
    pub fn link_file(&self, app_version: &str, exported_at: &str) -> Result<crate::backup::ExportFile> {
        let options = self.local_options(app_version, exported_at)?;
        let linked = self.linked_before()?.is_some();
        Ok(crate::backup::link_file(
            &self.replica_records()?,
            &options,
            linked,
        ))
    }

    fn local_options(&self, app_version: &str, exported_at: &str) -> Result<crate::backup::ExportOptions> {
        let profile = self.local.as_ref().ok_or(ReplicaError::NotLocal)?;
        Ok(crate::backup::ExportOptions {
            app_version: app_version.to_string(),
            exported_at: exported_at.to_string(),
            spaces: vec![crate::backup::ExportSpace::personal(&profile.space_id)],
        })
    }

    /// Reads an export file into this local profile (§4.2), in one
    /// transaction: the outer error is the storage, the inner the file (a
    /// refused file changes nothing). The edits that merge tags are stamped
    /// by this replica's clock.
    pub fn import_local(
        &mut self,
        file: &Value,
    ) -> Result<std::result::Result<crate::backup::Imported, crate::backup::ImportError>> {
        let space = self
            .local
            .as_ref()
            .ok_or(ReplicaError::NotLocal)?
            .space_id
            .clone();
        let records = self.replica_records()?;
        let imported = match crate::backup::import_file(&records, file, &space, &mut self.clock) {
            Ok(imported) => imported,
            Err(refused) => return Ok(Err(refused)),
        };
        let before: std::collections::HashMap<(&str, &str), &crate::backup::ReplicaRecord> = records
            .iter()
            .map(|r| ((r.entity_type.as_str(), r.id.as_str()), r))
            .collect();
        let tx = self.db.transaction()?;
        for record in &imported.records {
            if before.get(&(record.entity_type.as_str(), record.id.as_str())) == Some(&record) {
                continue;
            }
            let row = Record {
                entity_type: record.entity_type.clone(),
                id: record.id.clone(),
                data: record.data.clone(),
                field_ts: record.field_ts.clone(),
            };
            put_record(&tx, &row, Some(&record.space_id))?;
        }
        tx.commit()?;
        Ok(Ok(imported))
    }

    pub fn cursor(&self) -> Result<Cursor> {
        Ok(get_meta(&self.db, "cursor")?
            .and_then(|raw| crate::misc::parse_cursor(&raw))
            .unwrap_or_default())
    }

    /// The number of changes waiting to be sent.
    pub fn queue_len(&self) -> Result<usize> {
        Ok(self
            .db
            .query_row("SELECT count(*) FROM queue", [], |row| row.get::<_, i64>(0))? as usize)
    }

    /// Has this replica ever finished a pull?
    pub fn has_synced(&self) -> Result<bool> {
        Ok(get_meta(&self.db, "cursor")?.is_some())
    }

    /// Everything in the replica, deleted entities included.
    pub fn account(&self) -> Result<Account> {
        let mut account = Account::default();
        let mut statement = self
            .db
            .prepare("SELECT entity_type, data, field_ts FROM records")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (entity_type, data, stamps) = row?;
            if let Ok(data) = serde_json::from_str::<Obj>(&data) {
                let stamps: BTreeMap<String, String> = serde_json::from_str(&stamps).unwrap_or_default();
                if crate::model::uniform_stamps(stamps.values()) {
                    if let Some(id) = data.get("id").and_then(Value::as_str) {
                        account.uniform.insert(id.to_string());
                    }
                }
                account.add(&entity_type, &data);
            }
        }
        Ok(account)
    }

    /// The wall time (milliseconds) of one field's timestamp, per entity of a
    /// type: when that field was last set. For "New in Today" (conformance
    /// `today`, `newInToday`), which needs the day a task's `when` was set.
    pub fn field_set_at(
        &self,
        entity_type: &str,
        field: &str,
    ) -> Result<std::collections::HashMap<String, u64>> {
        let mut statement = self
            .db
            .prepare("SELECT id, field_ts FROM records WHERE entity_type = ?1")?;
        let rows = statement.query_map(params![entity_type], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (id, stamps) = row?;
            let stamps: BTreeMap<String, String> = serde_json::from_str(&stamps).unwrap_or_default();
            if let Some((wall, _, _)) = stamps.get(field).and_then(|ts| crate::hlc::parse(ts)) {
                out.insert(id, wall);
            }
        }
        Ok(out)
    }

    /// A local edit (section 8.3): every write becomes one change, applied to
    /// its record and queued in the same transaction.
    pub fn write(&mut self, writes: &[Write]) -> Result<()> {
        let tx = self.db.transaction()?;
        for write in writes {
            let (entity_type, entity_id, mut fields) = match write {
                Write::Create { entity_type, entity } => {
                    let id = entity
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    (entity_type.clone(), id, entity.clone())
                }
                Write::Change {
                    entity_type,
                    entity_id,
                    fields,
                } => (entity_type.clone(), entity_id.clone(), fields.clone()),
            };
            fields.remove("id");
            if fields.is_empty() || !entities::is_known_type(&entity_type) {
                continue;
            }
            let change = Change {
                id: ids::ulid(),
                entity_type,
                entity_id,
                fields,
                ts: self.clock.now(),
                client_id: self.clock.client_id().to_string(),
            };
            let (mut record, space) = get_record(&tx, &change.entity_type, &change.entity_id)?
                .unwrap_or_else(|| (Record::empty(&change.entity_type, &change.entity_id), None));
            record.apply(&change.fields, &change.ts);
            // A move names the target space; the record takes it at once.
            // In a local profile every record is in the local space.
            let space = change
                .fields
                .get("spaceId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or(space)
                .or_else(|| self.local.as_ref().map(|l| l.space_id.clone()));
            put_record(&tx, &record, space.as_deref())?;
            // Without a server nothing is sent: the records are the whole
            // state (spec/standalone.md §2.3), so nothing is queued.
            if self.local.is_some() {
                continue;
            }
            tx.execute(
                "INSERT INTO queue (change_id, entity_type, entity_id, change) VALUES (?1, ?2, ?3, ?4)",
                params![
                    change.id,
                    change.entity_type,
                    change.entity_id,
                    json_text(&change)
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// One sync round (section 8.4): push the queue, then pull what is new.
    pub fn sync(&mut self, transport: &dyn Transport) -> Result<SyncReport> {
        if self.local.is_some() {
            return Err(ReplicaError::NoServer);
        }
        let mut report = SyncReport::default();
        self.push(transport, &mut report)?;
        self.pull(transport, &mut report)?;
        Ok(report)
    }

    fn push(&mut self, transport: &dyn Transport, report: &mut SyncReport) -> Result<()> {
        loop {
            let batch = queued(&self.db, PUSH_BATCH)?;
            if batch.is_empty() {
                return Ok(());
            }
            let cursor = self.cursor()?;
            let sent: Vec<&str> = batch.iter().map(|c| c.id.as_str()).collect();
            match transport.push(&serde_json::json!(batch), &cursor) {
                Ok(answer) => {
                    let tx = self.db.transaction()?;
                    for id in &sent {
                        tx.execute("DELETE FROM queue WHERE change_id = ?1", [id])?;
                    }
                    for placed in answer
                        .get("placed")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        tx.execute(
                            "UPDATE records SET space_id = ?3 WHERE entity_type = ?1 AND id = ?2",
                            params![
                                placed["entityType"].as_str(),
                                placed["id"].as_str(),
                                placed["spaceId"].as_str()
                            ],
                        )?;
                    }
                    if let Some(update) = answer
                        .get("cursor")
                        .and_then(|c| crate::misc::parse_cursor(&c.to_string()))
                    {
                        set_meta(&tx, "cursor", &json_text(&merge_cursor(&cursor, Some(&update))))?;
                    }
                    tx.commit()?;
                    report.pushed += sent.len();
                }
                Err(ApiError::Refused {
                    status: 400,
                    error,
                    body,
                }) if error == "invalid_changes" => {
                    // These will never be accepted. Left in the queue they would
                    // block everything after them.
                    let refused: Vec<String> = body
                        .get("problems")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|p| p.get("changeId")?.as_str().map(str::to_string))
                        .collect();
                    if refused.is_empty() {
                        return Err(ReplicaError::InvalidBatch(body));
                    }
                    for id in &refused {
                        self.db.execute("DELETE FROM queue WHERE change_id = ?1", [id])?;
                    }
                    report.refused.extend(refused);
                }
                Err(ApiError::Refused {
                    status: 400, body, ..
                }) => return Err(ReplicaError::InvalidBatch(body)),
                Err(other) => return Err(other.into()),
            }
        }
    }

    fn pull(&mut self, transport: &dyn Transport, report: &mut SyncReport) -> Result<()> {
        let mut cursor = self.cursor()?;
        loop {
            let answer = transport.pull(&cursor)?;
            let next = answer
                .get("cursor")
                .and_then(|c| crate::misc::parse_cursor(&c.to_string()))
                .ok_or_else(|| ApiError::Unreachable("the pull answer has no cursor".into()))?;
            let tx = self.db.transaction()?;
            report.changed |= apply_pull(&tx, &mut self.clock, &answer)?;
            set_meta(&tx, "cursor", &json_text(&next))?;
            tx.commit()?;
            cursor = next;
            if answer.get("hasMore") != Some(&Value::Bool(true)) {
                return Ok(());
            }
        }
    }

    /// Forgets everything: for signing out. The file keeps its client id out
    /// of reach of the next user by being removed by the caller.
    pub fn clear(&mut self) -> Result<()> {
        self.db.execute_batch(
            "DELETE FROM records; DELETE FROM queue; DELETE FROM meta WHERE key = 'cursor';",
        )?;
        Ok(())
    }
}

/// Keeps the kind, level and `owner` of every space the server named (meta
/// key `spaces`: id → `{kind, level, owner}`), for a copy that keeps the
/// spaces the user owns, also offline (spec/standalone.md §7, step 2).
/// Removed spaces are forgotten.
fn remember_spaces(tx: &Transaction, spaces: &[&Value], answer: &Value) -> rusqlite::Result<()> {
    let mut known: serde_json::Map<String, Value> = get_meta(tx, "spaces")?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let before = known.clone();
    for space in spaces {
        if let Some(id) = space.get("id").and_then(Value::as_str) {
            let kind = space.get("kind").cloned().unwrap_or(Value::Null);
            let level = space.get("level").cloned().unwrap_or(Value::Null);
            // From 1.0.0-rc.5; absent from older servers (protocol.md §7.2).
            let owner = space.get("owner").cloned().unwrap_or(Value::Null);
            known.insert(
                id.to_string(),
                serde_json::json!({ "kind": kind, "level": level, "owner": owner }),
            );
        }
    }
    for removed in answer
        .get("removed")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(id) = removed.as_str() {
            known.remove(id);
        }
    }
    if known != before {
        set_meta(tx, "spaces", &Value::Object(known).to_string())?;
    }
    Ok(())
}

/// Applies one pull answer (section 8.7), in the order the protocol gives.
fn apply_pull(tx: &Transaction, clock: &mut Clock, answer: &Value) -> rusqlite::Result<bool> {
    let spaces: Vec<&Value> = answer
        .get("spaces")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .collect();
    let space_id = |space: &Value| {
        space
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let mut changed = false;
    remember_spaces(tx, &spaces, answer)?;

    // 1. Spaces to drop: the ones the user left, and the ones that come whole.
    let mut dropped: HashSet<String> = answer
        .get("removed")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(str::to_string))
        .collect();
    dropped.extend(
        spaces
            .iter()
            .filter(|s| s.get("entities").is_some())
            .map(|s| space_id(s)),
    );

    let queue = if dropped.is_empty() {
        vec![]
    } else {
        queued(tx, usize::MAX >> 1)?
    };

    // 2. Drop their records, but keep unsent work.
    if !dropped.is_empty() {
        let personal = spaces
            .iter()
            .find(|s| s.get("kind").and_then(Value::as_str) == Some("personal"))
            .map(|s| space_id(s));
        let unsent: HashSet<(&str, &str)> = queue
            .iter()
            .map(|c| (c.entity_type.as_str(), c.entity_id.as_str()))
            .collect();
        let rows: Vec<(String, String, Option<String>)> = {
            let mut statement = tx.prepare("SELECT entity_type, id, space_id FROM records")?;
            let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (entity_type, id, space) in rows {
            // A record without a space counts as living in the personal space.
            let lives_in = space.or_else(|| personal.clone());
            if lives_in.is_some_and(|s| dropped.contains(&s))
                && !unsent.contains(&(entity_type.as_str(), id.as_str()))
            {
                tx.execute(
                    "DELETE FROM records WHERE entity_type = ?1 AND id = ?2",
                    params![entity_type, id],
                )?;
                changed = true;
            }
        }
    }

    // 3. Snapshots replace what was there.
    let mut replaced: HashSet<(String, String)> = HashSet::new();
    for space in &spaces {
        for record in records_of(space.get("entities")) {
            record.field_ts.values().for_each(|ts| clock.receive(ts));
            put_record(tx, &record, Some(&space_id(space)))?;
            replaced.insert((record.entity_type.clone(), record.id.clone()));
            changed = true;
        }
    }

    // 4. Unsent changes go back on top of the records that were replaced.
    for change in &queue {
        if replaced.contains(&(change.entity_type.clone(), change.entity_id.clone())) {
            if let Some((mut record, space)) = get_record(tx, &change.entity_type, &change.entity_id)? {
                record.apply(&change.fields, &change.ts);
                put_record(tx, &record, space.as_deref())?;
            }
        }
    }

    // 5. Changes, oldest first. A change never moves a record.
    for space in &spaces {
        for value in space
            .get("changes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Ok(change) = serde_json::from_value::<Change>(value.clone()) else {
                continue;
            };
            clock.receive(&change.ts);
            if !entities::is_known_type(&change.entity_type) {
                continue;
            }
            let (mut record, lives_in) = get_record(tx, &change.entity_type, &change.entity_id)?
                .unwrap_or_else(|| {
                    (
                        Record::empty(&change.entity_type, &change.entity_id),
                        Some(space_id(space)),
                    )
                });
            record.apply(&change.fields, &change.ts);
            put_record(tx, &record, lives_in.as_deref())?;
            changed = true;
        }
    }

    // 6. Arrivals come as whole records, wherever they lived before.
    for space in &spaces {
        for record in records_of(space.get("arrived")) {
            record.field_ts.values().for_each(|ts| clock.receive(ts));
            put_record(tx, &record, Some(&space_id(space)))?;
            changed = true;
        }
    }

    // 7. Departures.
    for space in &spaces {
        for key in space.get("left").and_then(Value::as_array).into_iter().flatten() {
            tx.execute(
                "DELETE FROM records WHERE entity_type = ?1 AND id = ?2",
                params![key["entityType"].as_str(), key["id"].as_str()],
            )?;
            changed = true;
        }
    }
    Ok(changed)
}
