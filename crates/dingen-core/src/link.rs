//! Linking a local profile to an account (spec/standalone.md §5): the link
//! state kept on the device and the steps of §5.3. The app signs in, asks
//! the question of §6 and writes the safety copy where its platform keeps
//! files; these functions do the rest and keep the state so that an
//! interrupted link restarts safely.

use crate::api::{Api, ApiError, Transport};
use crate::backup::{ExportFile, ReplicaRecord};
use crate::replica::{Replica, ReplicaError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// How far a link got (§5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// Signed in; nothing was sent.
    SignedIn,
    /// The link file is being sent; whether it arrived is not known.
    Importing,
    /// The import happened; the app switches to the account.
    Switching,
}

/// The link state, `{ server, userId, phase }`, written before each step.
/// (The new ids of a copy are kept in the profile, §5.4.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkState {
    pub server: String,
    pub user_id: String,
    pub phase: Phase,
}

/// What a link needs from the server besides sync.
pub trait LinkServer: Transport {
    /// `POST /api/import?mode=merge` (api.md §5.10).
    fn import_merge(&self, file: &[u8]) -> Result<Value, ApiError>;
    /// `POST /api/auth/today-seen` (api.md §3.4).
    fn today_seen(&self, day: &str) -> Result<(), ApiError>;
}

impl LinkServer for Api {
    fn import_merge(&self, file: &[u8]) -> Result<Value, ApiError> {
        self.import(file, "merge")
    }

    fn today_seen(&self, day: &str) -> Result<(), ApiError> {
        Api::today_seen(self, day)
    }
}

/// Why a step failed. The local replica is untouched until the switch.
#[derive(Debug)]
pub enum LinkError {
    Api(ApiError),
    Replica(ReplicaError),
    /// The link state could not be written or removed.
    State(String),
}

impl From<ApiError> for LinkError {
    fn from(error: ApiError) -> Self {
        LinkError::Api(error)
    }
}

impl From<ReplicaError> for LinkError {
    fn from(error: ReplicaError) -> Self {
        match error {
            ReplicaError::Api(api) => LinkError::Api(api),
            other => LinkError::Replica(other),
        }
    }
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkError::Api(e) => write!(f, "{e}"),
            LinkError::Replica(e) => write!(f, "{e}"),
            LinkError::State(e) => write!(f, "the link state: {e}"),
        }
    }
}

/// A link in progress, with the file its state lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    path: PathBuf,
    pub state: LinkState,
}

impl Link {
    /// Step 1, after signing in: writes `signed-in`.
    pub fn start(path: &Path, server: &str, user_id: &str) -> Result<Link, LinkError> {
        let link = Link {
            path: path.to_path_buf(),
            state: LinkState {
                server: server.to_string(),
                user_id: user_id.to_string(),
                phase: Phase::SignedIn,
            },
        };
        link.save()?;
        Ok(link)
    }

    /// The link state found at start-up: a link that did not finish.
    pub fn found(path: &Path) -> Option<Link> {
        let state = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
        Some(Link {
            path: path.to_path_buf(),
            state,
        })
    }

    fn save(&self) -> Result<(), LinkError> {
        let text = serde_json::to_string(&self.state).map_err(|e| LinkError::State(e.to_string()))?;
        // Written whole, then moved in place: never half a state.
        let part = self.path.with_extension("part");
        std::fs::write(&part, text)
            .and_then(|_| std::fs::rename(&part, &self.path))
            .map_err(|e| LinkError::State(e.to_string()))
    }

    fn enter(&mut self, phase: Phase) -> Result<(), LinkError> {
        self.state.phase = phase;
        self.save()
    }

    /// Ends the link (done, or given up while `signed-in`): removes the state.
    pub fn end(self) -> Result<(), LinkError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(LinkError::State(e.to_string())),
        }
    }
}

/// Step 2: pulls the account into `account`, a new and empty replica for
/// this user, and says whether it has any live entity (then the app asks,
/// §6). The local replica is not touched.
pub fn look(account: &mut Replica, server: &dyn Transport) -> Result<bool, LinkError> {
    account.sync(server)?;
    let has_data = account
        .replica_records()?
        .iter()
        .any(|r| r.data.get("deleted").and_then(Value::as_bool) != Some(true));
    Ok(has_data)
}

/// Whether the app asks the question of §6 after [`look`]: when `account`
/// has a live entity that the link file of `local` will not send, under its
/// own id or under the new id of the copy's map (§5.4). An account that holds
/// only this device's data (an import of an earlier attempt that reached the
/// server) is merged without asking.
pub fn must_ask(account: &Replica, local: &Replica, link: &Link) -> Result<bool, LinkError> {
    let sent = sent_ids(local, link)?;
    Ok(account
        .replica_records()?
        .iter()
        .filter(|r| !is_deleted(r))
        .any(|r| !sent.contains(&(r.entity_type.clone(), r.id.clone()))))
}

/// The entities the link file will name, as far as they are known before it
/// is built: new ids not made yet cannot be in the account anyway.
fn sent_ids(local: &Replica, link: &Link) -> Result<HashSet<(String, String)>, LinkError> {
    let records = local.replica_records()?;
    let linked = local.linked_before()?.is_some();
    if !gets_new_ids(local, link)? {
        return Ok(records
            .iter()
            .filter(|r| linked || !is_deleted(r))
            .map(|r| (r.entity_type.clone(), r.id.clone()))
            .collect());
    }
    let map = local.re_ids(&link.state.server, &link.state.user_id)?;
    Ok(records
        .iter()
        .filter_map(|r| {
            let new = map.get(&format!("{}:{}", r.entity_type, r.id))?;
            Some((r.entity_type.clone(), new.clone()))
        })
        .collect())
}

/// A copy linked to another account on the same server than its first
/// (§5.4). Its own first account, or another server, keeps the ids.
fn gets_new_ids(local: &Replica, link: &Link) -> Result<bool, LinkError> {
    Ok(local
        .linked_before()?
        .is_some_and(|b| same_server(&b.server, &link.state.server) && b.user_id != link.state.user_id))
}

fn is_deleted(record: &ReplicaRecord) -> bool {
    record.data.get("deleted").and_then(Value::as_bool) == Some(true)
}

/// The link file of step 4 for this local profile: with tombstones for a
/// copy, and with new ids for a copy linked to another account on the same
/// server (§5.4). The new ids exist only in the file; the local replica
/// keeps its own. They come from the copy's map for that account, kept in
/// the profile, so every later link to that account names the same
/// entities; a record not in it yet gets one from `new_id`, and the map is
/// kept before the file is used. A record in the map that was deleted since
/// goes as its tombstone under the new id; other tombstones are left out.
pub fn link_file_for(
    local: &Replica,
    link: &Link,
    app_version: &str,
    now: &str,
    new_id: &mut dyn FnMut() -> String,
) -> Result<ExportFile, LinkError> {
    if !gets_new_ids(local, link)? {
        return Ok(local.link_file(app_version, now)?);
    }
    let (server, user_id) = (&link.state.server, &link.state.user_id);
    let profile = local.local_profile().ok_or(ReplicaError::NotLocal)?;
    let records = local.replica_records()?;
    // re_id takes the new ids in file order: per type, each by old id.
    let rank = |t: &str| {
        crate::backup::EXPORT_TYPES
            .iter()
            .position(|x| *x == t)
            .unwrap_or(crate::backup::EXPORT_TYPES.len())
    };
    let mut live: Vec<&ReplicaRecord> = records.iter().filter(|r| !is_deleted(r)).collect();
    live.sort_by(|a, b| {
        rank(&a.entity_type)
            .cmp(&rank(&b.entity_type))
            .then_with(|| a.id.cmp(&b.id))
    });
    let kept = local.re_ids(server, user_id)?;
    let mut map = kept.clone();
    let ids: Vec<String> = live
        .iter()
        .map(|r| {
            map.entry(format!("{}:{}", r.entity_type, r.id))
                .or_insert_with(&mut *new_id)
                .clone()
        })
        .collect();
    if map != kept {
        local.keep_re_ids(server, user_id, &map)?;
    }
    let mut fresh = crate::backup::re_id(&records, &ids).unwrap_or_default();
    // Deleted since an earlier attempt: deleted in the account too.
    for record in records.iter().filter(|r| is_deleted(r)) {
        if let Some(new) = map.get(&format!("{}:{}", record.entity_type, record.id)) {
            let mut tombstone = record.clone();
            tombstone.id = new.clone();
            tombstone.data.insert("id".into(), Value::String(new.clone()));
            fresh.push(tombstone);
        }
    }
    let options = crate::backup::ExportOptions {
        app_version: app_version.to_string(),
        exported_at: now.to_string(),
        spaces: vec![crate::backup::ExportSpace::personal(&profile.space_id)],
    };
    Ok(crate::backup::link_file(&fresh, &options, true))
}

fn same_server(a: &str, b: &str) -> bool {
    crate::api::normalize_server(a) == crate::api::normalize_server(b)
}

/// Step 4: writes `importing` and sends the link file. The server's answer
/// (`{ mode, counts, total, seq }`).
pub fn import(link: &mut Link, server: &dyn LinkServer, file: &ExportFile) -> Result<Value, LinkError> {
    link.enter(Phase::Importing)?;
    let bytes = serde_json::to_vec(file).map_err(|e| LinkError::State(e.to_string()))?;
    Ok(server.import_merge(&bytes)?)
}

/// Step 5: writes `switching`, sends the "New in Today" day when there is
/// one, and syncs `account`, which then holds the account with the local
/// data in it. The app then opens on `account`, removes the local replica
/// and calls [`Link::end`]; the safety copy stays.
pub fn switch(
    link: &mut Link,
    account: &mut Replica,
    server: &dyn LinkServer,
    today_seen: Option<&str>,
) -> Result<(), LinkError> {
    link.enter(Phase::Switching)?;
    if let Some(day) = today_seen {
        server.today_seen(day)?;
    }
    account.sync(server)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_is_written_read_and_removed() {
        let dir = std::env::temp_dir().join(format!("dingen-link-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("link.json");
        let mut link = Link::start(&path, "http://localhost:8183", "01USER").unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            r#"{"server":"http://localhost:8183","userId":"01USER","phase":"signed-in"}"#
        );
        link.enter(Phase::Importing).unwrap();
        assert_eq!(Link::found(&path).unwrap().state.phase, Phase::Importing);
        link.end().unwrap();
        assert!(Link::found(&path).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
