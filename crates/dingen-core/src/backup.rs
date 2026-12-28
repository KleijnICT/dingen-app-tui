//! A back-up in a file (spec/standalone.md §4): the export format of
//! api.md §5.9, written from the replica without a server.
//!
//! Importing a file comes later, with its conformance cases.

use crate::model::Obj;
use crate::record::Record;
use crate::replica::{Replica, ReplicaError};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// Always `"dingen-export"`.
pub const EXPORT_FORMAT: &str = "dingen-export";
/// The file format this writes.
pub const EXPORT_VERSION: u32 = 3;
/// The order of the types in the file: the containers, then what is in them.
pub const EXPORT_TYPES: [&str; 6] = ["area", "project", "heading", "task", "checklistItem", "tag"];

/// A space in the file: `personal` first, then shared ones.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExportSpace {
    pub id: String,
    pub kind: String,
}

/// One record: `data` is the entity, `fieldTs` the timestamp of every field
/// but `id`.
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
}

/// The export file (api.md §5.9).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportFile {
    pub format: &'static str,
    pub version: u32,
    pub app_version: String,
    pub exported_at: String,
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

/// The file for these records: the live (not deleted) ones in the given
/// spaces, per type, each sorted by id. `exported_at` is an ISO instant
/// with milliseconds (`2026-11-26T11:03:23.811Z`).
pub fn export(
    records: &[(Record, Option<String>)],
    spaces: &[ExportSpace],
    app_version: &str,
    exported_at: &str,
) -> ExportFile {
    let mut entities = ExportEntities::default();
    for (record, space) in records {
        let Some(space) = space.as_deref().filter(|s| spaces.iter().any(|x| x.id == *s)) else {
            continue;
        };
        if record.data.get("deleted").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(list) = entities.of_type(&record.entity_type) {
            list.push(ExportRecord {
                id: record.id.clone(),
                space_id: space.to_string(),
                data: record.data.clone(),
                field_ts: record.field_ts.clone(),
            });
        }
    }
    for list in [
        &mut entities.area,
        &mut entities.project,
        &mut entities.heading,
        &mut entities.task,
        &mut entities.checklist_item,
        &mut entities.tag,
    ] {
        list.sort_by(|a, b| a.id.cmp(&b.id));
    }
    ExportFile {
        format: EXPORT_FORMAT,
        version: EXPORT_VERSION,
        app_version: app_version.to_string(),
        exported_at: exported_at.to_string(),
        spaces: spaces.to_vec(),
        entities,
    }
}

/// The file name for a day (`YYYY-MM-DD`): `dingen-export-<day>.json`.
pub fn file_name(day: &str) -> String {
    format!("dingen-export-{day}.json")
}

impl Replica {
    /// The export of a local profile (spec/standalone.md §4.1): one personal
    /// space, the local one. A replica of an account answers `NotLocal`; its
    /// server exports it (`GET /api/export`).
    pub fn export_local(&self, app_version: &str, exported_at: &str) -> Result<ExportFile, ReplicaError> {
        let profile = self.local_profile().ok_or(ReplicaError::NotLocal)?;
        let spaces = [ExportSpace {
            id: profile.space_id.clone(),
            kind: "personal".into(),
        }];
        Ok(export(&self.records()?, &spaces, app_version, exported_at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(entity_type: &str, id: &str, deleted: bool) -> Record {
        let mut data = Obj::new();
        data.insert("id".into(), json!(id));
        data.insert("deleted".into(), json!(deleted));
        let mut field_ts = BTreeMap::new();
        field_ts.insert("deleted".into(), "000000000001000:00000:CLIENT".into());
        Record {
            entity_type: entity_type.into(),
            id: id.into(),
            data,
            field_ts,
        }
    }

    #[test]
    fn live_records_of_the_spaces_per_type_sorted_by_id() {
        let mine = Some("01SPACE".to_string());
        let records = vec![
            (record("task", "01B", false), mine.clone()),
            (record("tag", "01T", false), mine.clone()),
            (record("task", "01A", false), mine.clone()),
            (record("task", "01C", true), mine.clone()),
            (record("area", "01R", false), Some("01OTHER".into())),
            (record("area", "01Q", false), mine.clone()),
        ];
        let spaces = [ExportSpace {
            id: "01SPACE".into(),
            kind: "personal".into(),
        }];
        let written = export(&records, &spaces, "1.0.0-rc.5", "2026-12-28T10:00:00.000Z");
        // The text keeps the order of api.md §5.9: the fields, then the types.
        let text = written.to_text();
        let at = |key: &str| text.find(&format!("\"{key}\"")).unwrap();
        assert!(at("format") < at("version") && at("version") < at("appVersion"));
        assert!(at("exportedAt") < at("spaces") && at("spaces") < at("entities"));
        let order: Vec<usize> = EXPORT_TYPES.iter().map(|t| at(t)).collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "types in order");
        let file = written.to_json();
        assert_eq!(file["format"], json!("dingen-export"));
        assert_eq!(file["version"], json!(3));
        assert_eq!(file["appVersion"], json!("1.0.0-rc.5"));
        assert_eq!(file["exportedAt"], json!("2026-12-28T10:00:00.000Z"));
        assert_eq!(file["spaces"], json!([{ "id": "01SPACE", "kind": "personal" }]));
        let ids = |t: &str| -> Vec<Value> {
            file["entities"][t]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].clone())
                .collect()
        };
        assert_eq!(ids("task"), [json!("01A"), json!("01B")]);
        assert_eq!(ids("area"), [json!("01Q")]);
        assert_eq!(ids("tag"), [json!("01T")]);
        assert!(ids("project").is_empty() && ids("heading").is_empty() && ids("checklistItem").is_empty());
        let task = &file["entities"]["task"][0];
        assert_eq!(task["spaceId"], json!("01SPACE"));
        assert_eq!(task["fieldTs"]["deleted"], json!("000000000001000:00000:CLIENT"));
        assert_eq!(task["data"]["id"], json!("01A"));
        assert_eq!(file_name("2026-12-28"), "dingen-export-2026-12-28.json");
    }
}
