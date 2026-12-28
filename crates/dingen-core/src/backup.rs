//! A back-up in a file without a server, and the file that links a
//! stand-alone replica to an account (spec/standalone.md §4, §5). The file is
//! the export format of api.md §5.9, so files go both ways between apps and
//! servers. The reference is `packages/core/src/backup.ts`; the conformance
//! suite `backup` pins both.

use crate::entities;
use crate::hlc::Clock;
use crate::misc::normalize_tag;
use crate::model::Obj;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// Always `"dingen-export"`.
pub const EXPORT_FORMAT: &str = "dingen-export";
/// The file format this writes and reads.
pub const EXPORT_VERSION: u32 = 3;
/// The order of the types in the file: the containers, then what is in them.
pub const EXPORT_TYPES: [&str; 6] = ["area", "project", "heading", "task", "checklistItem", "tag"];

/// At most this many problems are named for a refused file.
const MAX_ISSUES: usize = 20;

/// A record of a replica: the entity with its field timestamps, and the
/// space it lives in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaRecord {
    pub entity_type: String,
    pub id: String,
    pub space_id: String,
    pub data: Obj,
    #[serde(default)]
    pub field_ts: BTreeMap<String, String>,
}

impl ReplicaRecord {
    fn is_deleted(&self) -> bool {
        self.data.get("deleted").and_then(Value::as_bool) == Some(true)
    }

    /// "Last writer wins" per field: a field takes the value when `ts` is
    /// newer than what set it last.
    fn apply(&mut self, fields: &Obj, ts: &str) {
        for (field, value) in fields {
            if field == "id" {
                continue;
            }
            if self
                .field_ts
                .get(field)
                .is_none_or(|current| ts > current.as_str())
            {
                self.data.insert(field.clone(), value.clone());
                self.field_ts.insert(field.clone(), ts.to_string());
            }
        }
    }
}

/// A space in the file: `personal` or `shared`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportSpace {
    pub id: String,
    pub kind: String,
}

impl ExportSpace {
    pub fn personal(id: &str) -> ExportSpace {
        ExportSpace {
            id: id.to_string(),
            kind: "personal".into(),
        }
    }
}

/// One record in the file: `data` is the entity, `fieldTs` the timestamp of
/// every field but `id`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRecord {
    pub id: String,
    pub space_id: String,
    pub data: Obj,
    pub field_ts: BTreeMap<String, String>,
}

/// The records per type, in the order of [`EXPORT_TYPES`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ExportEntities {
    pub area: Vec<ExportRecord>,
    pub project: Vec<ExportRecord>,
    pub heading: Vec<ExportRecord>,
    pub task: Vec<ExportRecord>,
    #[serde(rename = "checklistItem")]
    pub checklist_item: Vec<ExportRecord>,
    pub tag: Vec<ExportRecord>,
}

impl ExportEntities {
    fn of_type(&mut self, entity_type: &str) -> Option<&mut Vec<ExportRecord>> {
        Some(match entity_type {
            "area" => &mut self.area,
            "project" => &mut self.project,
            "heading" => &mut self.heading,
            "task" => &mut self.task,
            "checklistItem" => &mut self.checklist_item,
            "tag" => &mut self.tag,
            _ => return None,
        })
    }

    fn lists(&mut self) -> [&mut Vec<ExportRecord>; 6] {
        [
            &mut self.area,
            &mut self.project,
            &mut self.heading,
            &mut self.task,
            &mut self.checklist_item,
            &mut self.tag,
        ]
    }
}

/// The export file (api.md §5.9).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportFile {
    pub format: &'static str,
    pub version: u32,
    pub app_version: String,
    pub exported_at: String,
    /// The spaces in the file, the personal space first.
    pub spaces: Vec<ExportSpace>,
    pub entities: ExportEntities,
}

impl ExportFile {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The file's text, its keys in the order of api.md §5.9.
    pub fn to_text(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }
}

/// What goes in a file besides the records.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportOptions {
    /// The version of the app that writes the file.
    pub app_version: String,
    /// An instant (ISO 8601 with milliseconds).
    pub exported_at: String,
    /// The spaces to write. Stand-alone that is the local personal space
    /// only; a linked replica gives its personal space and the shared spaces
    /// the user owns. Records in other spaces are left out.
    pub spaces: Vec<ExportSpace>,
}

fn write(records: &[ReplicaRecord], options: &ExportOptions, with_tombstones: bool) -> ExportFile {
    let (personal, shared): (Vec<_>, Vec<_>) =
        options.spaces.iter().cloned().partition(|s| s.kind == "personal");
    let spaces: Vec<ExportSpace> = personal.into_iter().chain(shared).collect();
    let in_file: BTreeSet<&str> = spaces.iter().map(|s| s.id.as_str()).collect();
    let mut entities = ExportEntities::default();
    for record in records {
        if !in_file.contains(record.space_id.as_str()) || (record.is_deleted() && !with_tombstones) {
            continue;
        }
        if let Some(list) = entities.of_type(&record.entity_type) {
            list.push(ExportRecord {
                id: record.id.clone(),
                space_id: record.space_id.clone(),
                data: record.data.clone(),
                field_ts: record.field_ts.clone(),
            });
        }
    }
    for list in entities.lists() {
        list.sort_by(|a, b| a.id.cmp(&b.id));
    }
    ExportFile {
        format: EXPORT_FORMAT,
        version: EXPORT_VERSION,
        app_version: options.app_version.clone(),
        exported_at: options.exported_at.clone(),
        spaces,
        entities,
    }
}

/// The back-up file of a replica (standalone.md §4.1): its live records, as
/// `GET /api/export` writes them.
pub fn export_file(records: &[ReplicaRecord], options: &ExportOptions) -> ExportFile {
    write(records, options, false)
}

/// The file that links a replica to an account (standalone.md §5.3, step 4):
/// as the back-up, plus the tombstones when the replica was linked before (a
/// copy, §7). A replica that was always stand-alone leaves them out: those
/// entities never existed anywhere else.
pub fn link_file(records: &[ReplicaRecord], options: &ExportOptions, linked: bool) -> ExportFile {
    write(records, options, linked)
}

/// The file name for a day (`YYYY-MM-DD`): `dingen-export-<day>.json`.
pub fn file_name(day: &str) -> String {
    format!("dingen-export-{day}.json")
}

// --- reading a file ---

/// A clock for the edits an import makes: the app's HLC, or the stamps of a
/// conformance case.
pub trait Stamps {
    fn receive(&mut self, ts: &str);
    fn now(&mut self) -> String;
}

impl Stamps for Clock {
    fn receive(&mut self, ts: &str) {
        Clock::receive(self, ts)
    }

    fn now(&mut self) -> String {
        Clock::now(self)
    }
}

/// Counts per type, as in the server's answer (api.md §5.10).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ImportCounts {
    pub created: u64,
    pub updated: u64,
    pub unchanged: u64,
    /// Always 0 without a server.
    pub skipped: u64,
}

/// A file read into a replica.
#[derive(Debug, Clone, PartialEq)]
pub struct Imported {
    /// The whole replica after the import, per type in file order, each by id.
    pub records: Vec<ReplicaRecord>,
    /// Per type, in file order.
    pub counts: Vec<(&'static str, ImportCounts)>,
    pub total: ImportCounts,
}

impl Imported {
    pub fn counts_json(&self) -> Value {
        let counts: serde_json::Map<String, Value> = self
            .counts
            .iter()
            .map(|(t, c)| (t.to_string(), json!(c)))
            .collect();
        Value::Object(counts)
    }
}

/// Why a file was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    /// Not an export file of version 3; the problems, at most [`MAX_ISSUES`].
    Invalid(Vec<String>),
    /// A file of format version 1 or 2: a server reads it, the app does not.
    OldFormat(u64),
}

impl ImportError {
    /// The first problem, for a message.
    pub fn issue(&self) -> String {
        match self {
            ImportError::Invalid(issues) => issues.first().cloned().unwrap_or_default(),
            ImportError::OldFormat(v) => format!("version: format {v} is read by a server, not by the app"),
        }
    }
}

struct Parsed {
    entity_type: &'static str,
    id: String,
    data: Obj,
    field_ts: BTreeMap<String, String>,
}

/// An HLC timestamp as protocol.md §3 writes it: `^\d{15}:\d{5}:[0-9A-Z]+$`.
fn is_timestamp(ts: &str) -> bool {
    let mut parts = ts.splitn(3, ':');
    let (Some(wall), Some(counter), Some(client)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    wall.len() == 15
        && wall.bytes().all(|b| b.is_ascii_digit())
        && counter.len() == 5
        && counter.bytes().all(|b| b.is_ascii_digit())
        && !client.is_empty()
        && client
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_uppercase())
}

/// Checks a whole file, as the server does (api.md §5.10). Version 3 only.
fn parse(file: &Value) -> Result<Vec<Parsed>, ImportError> {
    let invalid = |issue: &str| ImportError::Invalid(vec![issue.to_string()]);
    let Some(root) = file.as_object() else {
        return Err(invalid("(root): not an object"));
    };
    if root.get("format").and_then(Value::as_str) != Some(EXPORT_FORMAT) {
        return Err(invalid("format: not a Dingen export"));
    }
    let Some(version) = root.get("version").and_then(Value::as_f64) else {
        return Err(invalid("version: not a number"));
    };
    let Some(spaces) = root.get("spaces").and_then(Value::as_array) else {
        return Err(invalid("spaces: not a list"));
    };
    let Some(entities) = root.get("entities").and_then(Value::as_object) else {
        return Err(invalid("entities: not an object"));
    };
    let mut issues = vec![];
    let mut space_ids = BTreeSet::new();
    let mut personal = 0;
    for (index, space) in spaces.iter().enumerate() {
        let id = space
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty());
        let kind = space.get("kind").and_then(Value::as_str);
        match (id, kind) {
            (Some(id), Some(kind @ ("personal" | "shared"))) => {
                if !space_ids.insert(id.to_string()) {
                    issues.push(format!("spaces[{index}]: id {id} twice"));
                }
                if kind == "personal" {
                    personal += 1;
                }
            }
            _ => issues.push(format!("spaces[{index}]: not a space")),
        }
    }
    if personal > 1 {
        issues.push("spaces: more than one personal space".into());
    }
    for key in entities.keys() {
        // Step-by-step reviews of files before 1.0.0-beta.1: accepted, left out.
        if !EXPORT_TYPES.contains(&key.as_str()) && key != "review" {
            issues.push(format!("entities.{key}: unknown type"));
        }
    }
    if !issues.is_empty() {
        issues.truncate(MAX_ISSUES);
        return Err(ImportError::Invalid(issues));
    }
    if version != f64::from(EXPORT_VERSION) {
        return Err(ImportError::OldFormat(version as u64));
    }
    let mut records = vec![];
    let mut seen = BTreeSet::new();
    for entity_type in EXPORT_TYPES {
        let list = match entities.get(entity_type) {
            None => continue,
            Some(Value::Array(list)) => list,
            Some(_) => {
                issues.push(format!("entities.{entity_type}: not a list"));
                continue;
            }
        };
        for (index, record) in list.iter().enumerate() {
            let at = format!("{entity_type}[{index}]");
            let id = record.get("id").and_then(Value::as_str);
            let data = record.get("data").and_then(Value::as_object);
            let field_ts = record.get("fieldTs").and_then(Value::as_object);
            let (Some(id), Some(data), Some(field_ts)) = (id, data, field_ts) else {
                issues.push(format!("{at}: not a record"));
                continue;
            };
            let mut stamps = BTreeMap::new();
            for (field, ts) in field_ts {
                match ts.as_str().filter(|ts| is_timestamp(ts)) {
                    Some(ts) => {
                        stamps.insert(field.clone(), ts.to_string());
                    }
                    None => issues.push(format!("{at}.fieldTs.{field}: not a timestamp")),
                }
            }
            match record.get("spaceId") {
                None => {}
                Some(Value::String(space)) if space_ids.contains(space) => {}
                Some(space) => issues.push(format!("{at}: unknown space {space}")),
            }
            if !seen.insert((entity_type, id.to_string())) {
                issues.push(format!("{at}: id {id} twice"));
            }
            if data.get("id").and_then(Value::as_str) != Some(id) {
                issues.push(format!("{at}: data.id differs from id"));
            }
            if !entities::is_valid_strict(entity_type, data) {
                issues.push(format!("{at}: not a valid {entity_type}"));
            }
            for field in data.keys() {
                if field != "id" && !stamps.contains_key(field) {
                    issues.push(format!("{at}: no timestamp for {field}"));
                }
            }
            let mut data = data.clone();
            if entity_type == "tag" {
                if let Some(title) = data.get("title").and_then(Value::as_str) {
                    let title = normalize_tag(title);
                    data.insert("title".into(), json!(title));
                }
            }
            records.push(Parsed {
                entity_type,
                id: id.to_string(),
                data,
                field_ts: stamps,
            });
        }
    }
    if !issues.is_empty() {
        issues.truncate(MAX_ISSUES);
        return Err(ImportError::Invalid(issues));
    }
    Ok(records)
}

fn type_rank(entity_type: &str) -> usize {
    EXPORT_TYPES
        .iter()
        .position(|t| *t == entity_type)
        .unwrap_or(EXPORT_TYPES.len())
}

/// Per type in file order, each by id.
fn sorted(mut records: Vec<ReplicaRecord>) -> Vec<ReplicaRecord> {
    records.sort_by(|a, b| {
        type_rank(&a.entity_type)
            .cmp(&type_rank(&b.entity_type))
            .then_with(|| a.id.cmp(&b.id))
    });
    records
}

type Key = (String, String);

fn key_of(entity_type: &str, id: &str) -> Key {
    (entity_type.to_string(), id.to_string())
}

/// Reads a file into a replica, on the device (standalone.md §4.2). Every
/// field of the file is merged with "last writer wins" on its own timestamp,
/// so the same file twice changes nothing. Every new record goes to
/// `space_id`; a record the replica has keeps its space. Then tags with the
/// same name under the same parent become one, stamped by `clock`. A file
/// with a problem changes nothing.
pub fn import_file(
    records: &[ReplicaRecord],
    file: &Value,
    space_id: &str,
    clock: &mut dyn Stamps,
) -> Result<Imported, ImportError> {
    let parsed = parse(file)?;
    let mut replica: HashMap<Key, ReplicaRecord> = records
        .iter()
        .map(|r| (key_of(&r.entity_type, &r.id), r.clone()))
        .collect();
    let mut counts: Vec<(&'static str, ImportCounts)> = EXPORT_TYPES
        .iter()
        .map(|t| (*t, ImportCounts::default()))
        .collect();

    for incoming in parsed {
        let key = key_of(incoming.entity_type, &incoming.id);
        let existing = replica.get(&key);
        let is_new = existing.is_none();
        let mut next = existing.cloned().unwrap_or_else(|| {
            let mut data = Obj::new();
            data.insert("id".into(), json!(incoming.id));
            ReplicaRecord {
                entity_type: incoming.entity_type.to_string(),
                id: incoming.id.clone(),
                space_id: space_id.to_string(),
                data,
                field_ts: BTreeMap::new(),
            }
        });
        let mut changed = false;
        for (field, value) in &incoming.data {
            if field == "id" {
                continue;
            }
            let ts = &incoming.field_ts[field];
            if next.field_ts.get(field).is_none_or(|current| ts > current) {
                next.data.insert(field.clone(), value.clone());
                next.field_ts.insert(field.clone(), ts.clone());
                changed = true;
            }
        }
        let bucket = &mut counts[type_rank(incoming.entity_type)].1;
        if is_new {
            bucket.created += 1;
        } else if changed {
            bucket.updated += 1;
        } else {
            bucket.unchanged += 1;
        }
        if changed || is_new {
            replica.insert(key, next);
        }
    }

    merge_tags(&mut replica, clock);

    let mut total = ImportCounts::default();
    for (_, c) in &counts {
        total.created += c.created;
        total.updated += c.updated;
        total.unchanged += c.unchanged;
    }
    Ok(Imported {
        records: sorted(replica.into_values().collect()),
        counts,
        total,
    })
}

// --- tags with the same name ---

/// A tag as the merge sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct TagRow {
    pub id: String,
    pub title: String,
    pub parent_id: Option<String>,
    pub created_at: String,
}

/// What merging tags with the same name changes (`tagCleanup.ts`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TagCleanup {
    /// Tags that stay but change: a normalized title and/or a new parent
    /// (`Some(None)` is no parent).
    pub updates: BTreeMap<String, (Option<String>, Option<Option<String>>)>,
    /// A removed tag id and the tag that stays in its place.
    pub merged: BTreeMap<String, String>,
}

/// Which tags of one space change (pure). Tags merge when their normalized
/// titles are equal and their parents are the same after merging, so merging
/// two parents can make their children equal too; repeated until stable. The
/// oldest (`createdAt`, then id) stays.
pub fn plan_tag_cleanup(tags: &[TagRow]) -> TagCleanup {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    fn keeper_of(merged: &BTreeMap<String, String>, id: &str) -> String {
        let mut current = id.to_string();
        while let Some(next) = merged.get(&current) {
            current = next.clone();
        }
        current
    }
    let mut ordered: Vec<&TagRow> = tags.iter().collect();
    ordered.sort_by(|a, b| a.created_at.cmp(&b.created_at).then_with(|| a.id.cmp(&b.id)));
    let mut changed = true;
    while changed {
        changed = false;
        let mut seen: HashMap<(String, String), String> = HashMap::new();
        for tag in &ordered {
            if merged.contains_key(&tag.id) {
                continue;
            }
            let title = normalize_tag(&tag.title);
            if title.is_empty() {
                continue;
            }
            let parent = tag
                .parent_id
                .as_deref()
                .map(|p| keeper_of(&merged, p))
                .unwrap_or_default();
            match seen.get(&(parent.clone(), title.clone())) {
                Some(keeper) => {
                    merged.insert(tag.id.clone(), keeper.clone());
                    changed = true;
                }
                None => {
                    seen.insert((parent, title), tag.id.clone());
                }
            }
        }
    }
    let mut updates = BTreeMap::new();
    for tag in tags {
        if merged.contains_key(&tag.id) {
            continue;
        }
        let title = normalize_tag(&tag.title);
        let new_title = (!title.is_empty() && title != tag.title).then_some(title);
        let new_parent = tag
            .parent_id
            .as_deref()
            .filter(|p| merged.contains_key(*p))
            .map(|p| {
                let parent = keeper_of(&merged, p);
                (parent != tag.id).then_some(parent)
            });
        if new_title.is_some() || new_parent.is_some() {
            updates.insert(tag.id.clone(), (new_title, new_parent));
        }
    }
    let finals: Vec<(String, String)> = merged
        .keys()
        .map(|id| (id.clone(), keeper_of(&merged, id)))
        .collect();
    merged.extend(finals);
    TagCleanup { updates, merged }
}

fn text(data: &Obj, field: &str) -> Option<String> {
    data.get(field).and_then(Value::as_str).map(str::to_string)
}

/// Tags with the same name under the same parent become one: the oldest
/// stays. The edits: changed tags by id, then projects and tasks whose
/// `tagIds` change (projects first, each by id), then the deleted tags by id;
/// each stamped by `clock` after it received every timestamp there is.
fn merge_tags(replica: &mut HashMap<Key, ReplicaRecord>, clock: &mut dyn Stamps) {
    let live = |replica: &HashMap<Key, ReplicaRecord>, entity_type: &str| -> Vec<ReplicaRecord> {
        let mut list: Vec<ReplicaRecord> = replica
            .values()
            .filter(|r| r.entity_type == entity_type && !r.is_deleted())
            .cloned()
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    };
    let tags = live(replica, "tag");
    let plan = plan_tag_cleanup(
        &tags
            .iter()
            .map(|r| TagRow {
                id: r.id.clone(),
                title: text(&r.data, "title").unwrap_or_default(),
                parent_id: text(&r.data, "parentId"),
                created_at: text(&r.data, "createdAt").unwrap_or_default(),
            })
            .collect::<Vec<_>>(),
    );
    if plan.updates.is_empty() && plan.merged.is_empty() {
        return;
    }
    let mut writes: Vec<(Key, Obj)> = vec![];
    for tag in &tags {
        if let Some((title, parent)) = plan.updates.get(&tag.id) {
            let mut fields = Obj::new();
            if let Some(title) = title {
                fields.insert("title".into(), json!(title));
            }
            if let Some(parent) = parent {
                fields.insert("parentId".into(), json!(parent));
            }
            writes.push((key_of("tag", &tag.id), fields));
        }
    }
    for record in live(replica, "project").into_iter().chain(live(replica, "task")) {
        let tag_ids: Vec<String> = record
            .data
            .get("tagIds")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if !tag_ids.iter().any(|id| plan.merged.contains_key(id)) {
            continue;
        }
        let mut next: Vec<String> = vec![];
        for id in tag_ids {
            let id = plan.merged.get(&id).cloned().unwrap_or(id);
            if !next.contains(&id) {
                next.push(id);
            }
        }
        let mut fields = Obj::new();
        fields.insert("tagIds".into(), json!(next));
        writes.push((key_of(&record.entity_type, &record.id), fields));
    }
    for tag in &tags {
        if plan.merged.contains_key(&tag.id) {
            let mut fields = Obj::new();
            fields.insert("deleted".into(), json!(true));
            writes.push((key_of("tag", &tag.id), fields));
        }
    }
    for record in replica.values() {
        for ts in record.field_ts.values() {
            clock.receive(ts);
        }
    }
    for (key, fields) in writes {
        let ts = clock.now();
        if let Some(record) = replica.get_mut(&key) {
            record.apply(&fields, &ts);
        }
    }
}

// --- new ids for a copy ---

/// The fields that refer to another entity, with the type they refer to.
/// `tagIds` is a list of tag ids.
fn references(entity_type: &str) -> &'static [(&'static str, &'static str)] {
    match entity_type {
        "project" => &[("areaId", "area")],
        "heading" => &[("projectId", "project")],
        "task" => &[
            ("projectId", "project"),
            ("headingId", "heading"),
            ("areaId", "area"),
            ("templateId", "task"),
        ],
        "checklistItem" => &[("taskId", "task")],
        "tag" => &[("parentId", "tag")],
        _ => &[],
    }
}

/// Gives every live entity a new id and changes every reference with it
/// (standalone.md §5.4): before a copy is linked to another account on the
/// same server. `ids` are the new ids, taken in file order (per type, each by
/// old id); `None` when there are fewer than live records. Tombstones are left
/// out. A reference to an entity not in the replica stays. Field timestamps
/// stay.
pub fn re_id(records: &[ReplicaRecord], ids: &[String]) -> Option<Vec<ReplicaRecord>> {
    let live: Vec<ReplicaRecord> = sorted(records.to_vec())
        .into_iter()
        .filter(|r| !r.is_deleted())
        .collect();
    if ids.len() < live.len() {
        return None;
    }
    let map: HashMap<Key, String> = live
        .iter()
        .zip(ids)
        .map(|(r, id)| (key_of(&r.entity_type, &r.id), id.clone()))
        .collect();
    let new_id = |entity_type: &str, id: &str| map.get(&key_of(entity_type, id)).cloned();
    let out = live
        .iter()
        .map(|r| {
            let id = new_id(&r.entity_type, &r.id).unwrap_or_else(|| r.id.clone());
            let mut data = r.data.clone();
            data.insert("id".into(), json!(id));
            for (field, target) in references(&r.entity_type) {
                if let Some(old) = data.get(*field).and_then(Value::as_str) {
                    if let Some(new) = new_id(target, old) {
                        data.insert(field.to_string(), json!(new));
                    }
                }
            }
            if let Some(tags) = data.get("tagIds").and_then(Value::as_array) {
                let tags: Vec<Value> = tags
                    .iter()
                    .map(|t| match t.as_str().and_then(|t| new_id("tag", t)) {
                        Some(new) => json!(new),
                        None => t.clone(),
                    })
                    .collect();
                data.insert("tagIds".into(), Value::Array(tags));
            }
            ReplicaRecord {
                entity_type: r.entity_type.clone(),
                id,
                space_id: r.space_id.clone(),
                data,
                field_ts: r.field_ts.clone(),
            }
        })
        .collect();
    Some(sorted(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(entity_type: &str, id: &str, space: &str, deleted: bool) -> ReplicaRecord {
        let mut data = Obj::new();
        data.insert("id".into(), json!(id));
        data.insert("deleted".into(), json!(deleted));
        let mut field_ts = BTreeMap::new();
        field_ts.insert("deleted".into(), "000000000001000:00000:CLIENT".into());
        ReplicaRecord {
            entity_type: entity_type.into(),
            id: id.into(),
            space_id: space.into(),
            data,
            field_ts,
        }
    }

    #[test]
    fn the_text_keeps_the_order_of_the_format() {
        let records = vec![
            record("tag", "01T", "01S", false),
            record("task", "01A", "01S", false),
            record("area", "01Q", "01S", false),
        ];
        let options = ExportOptions {
            app_version: "1.0.0-rc.5".into(),
            exported_at: "2026-12-28T10:00:00.000Z".into(),
            spaces: vec![ExportSpace::personal("01S")],
        };
        let text = export_file(&records, &options).to_text();
        let at = |key: &str| text.find(&format!("\"{key}\"")).unwrap();
        assert!(at("format") < at("version") && at("version") < at("appVersion"));
        assert!(at("exportedAt") < at("spaces") && at("spaces") < at("entities"));
        let order: Vec<usize> = EXPORT_TYPES.iter().map(|t| at(t)).collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "types in order");
        assert_eq!(file_name("2026-12-28"), "dingen-export-2026-12-28.json");
    }

    #[test]
    fn a_timestamp_has_the_shape_of_protocol_3() {
        assert!(is_timestamp("001796115660000:00000:DEVICE"));
        assert!(is_timestamp("001796115660000:00001:01ABC"));
        assert!(!is_timestamp("1796115660000:00000:DEVICE"));
        assert!(!is_timestamp("001796115660000:00000:device"));
        assert!(!is_timestamp("001796115660000:00000:"));
    }

    #[test]
    fn merging_parents_makes_their_children_one_as_well() {
        let tag = |id: &str, title: &str, parent: Option<&str>, at: &str| TagRow {
            id: id.into(),
            title: title.into(),
            parent_id: parent.map(str::to_string),
            created_at: at.into(),
        };
        let plan = plan_tag_cleanup(&[
            tag("A", "Werk", None, "2026-01-01"),
            tag("B", "werk", None, "2026-02-01"),
            tag("C", "mail", Some("A"), "2026-01-01"),
            tag("D", "Mail", Some("B"), "2026-02-01"),
        ]);
        assert_eq!(plan.merged.get("B").map(String::as_str), Some("A"));
        assert_eq!(plan.merged.get("D").map(String::as_str), Some("C"));
        assert_eq!(plan.updates.get("A"), Some(&(Some("werk".to_string()), None)));
    }
}
