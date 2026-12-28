//! A replica without a server (spec/standalone.md §2.2, §2.3).

use dingen_core::actions::Write;
use dingen_core::api::{ApiError, Transport};
use dingen_core::misc::Cursor;
use dingen_core::model::Obj;
use dingen_core::replica::{Replica, ReplicaError};
use dingen_core::{entities, ids};
use serde_json::{json, Value};

/// A server that must never be called.
struct Nobody;

impl Transport for Nobody {
    fn pull(&self, _cursor: &Cursor) -> Result<Value, ApiError> {
        panic!("a local profile pulled")
    }

    fn push(&self, _changes: &Value, _cursor: &Cursor) -> Result<Value, ApiError> {
        panic!("a local profile pushed")
    }
}

const TASK: &str = "01M83XJA6GPT2FAVXC6RP7S4X3";

fn fields(value: Value) -> Obj {
    value.as_object().cloned().unwrap()
}

fn new_task(title: &str) -> Write {
    Write::Create {
        entity_type: "task".into(),
        entity: entities::new_entity(
            "task",
            TASK,
            "2026-03-10T09:00:00.000Z",
            &fields(json!({ "title": title })),
        )
        .unwrap(),
    }
}

fn temp_file(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dingen-local-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("replica.sqlite")
}

#[test]
fn a_new_replica_becomes_a_local_profile_with_ids_of_its_own() {
    let mut replica = Replica::in_memory().unwrap();
    assert_eq!(replica.local_profile(), None);
    let profile = replica.make_local().unwrap();
    assert!(ids::is_ulid(&profile.user_id));
    assert!(ids::is_ulid(&profile.space_id));
    assert_ne!(profile.user_id, profile.space_id);
    // Asked again: the same profile.
    assert_eq!(replica.make_local().unwrap(), profile);
    assert_eq!(replica.local_profile(), Some(&profile));
}

#[test]
fn an_edit_is_applied_with_timestamps_in_the_local_space_and_not_queued() {
    let mut replica = Replica::in_memory().unwrap();
    let profile = replica.make_local().unwrap();
    replica.write(&[new_task("Buy milk")]).unwrap();
    replica
        .write(&[Write::Change {
            entity_type: "task".into(),
            entity_id: TASK.into(),
            fields: fields(json!({ "title": "Buy oat milk" })),
        }])
        .unwrap();
    assert_eq!(replica.queue_len().unwrap(), 0);
    let records = replica.records().unwrap();
    assert_eq!(records.len(), 1);
    let (record, space) = &records[0];
    assert_eq!(space.as_deref(), Some(profile.space_id.as_str()));
    assert_eq!(record.data["title"], json!("Buy oat milk"));
    // Every field but the id carries its timestamp, from this client.
    assert!(!record.field_ts.contains_key("id"));
    assert_eq!(record.field_ts.len(), record.data.len() - 1);
    assert!(record
        .field_ts
        .values()
        .all(|ts| ts.ends_with(replica.client_id())));
    assert!(record.field_ts["title"] > record.field_ts["notes"]);
}

#[test]
fn a_deleted_entity_stays_as_a_tombstone() {
    let mut replica = Replica::in_memory().unwrap();
    replica.make_local().unwrap();
    replica.write(&[new_task("Gone soon")]).unwrap();
    replica
        .write(&[Write::Change {
            entity_type: "task".into(),
            entity_id: TASK.into(),
            fields: fields(json!({ "deleted": true })),
        }])
        .unwrap();
    let records = replica.records().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0.data["deleted"], json!(true));
}

#[test]
fn a_local_profile_never_syncs() {
    let mut replica = Replica::in_memory().unwrap();
    replica.make_local().unwrap();
    replica.write(&[new_task("Offline")]).unwrap();
    assert!(matches!(replica.sync(&Nobody), Err(ReplicaError::NoServer)));
    assert!(!replica.has_synced().unwrap());
}

#[test]
fn a_replica_with_data_does_not_become_local() {
    let mut replica = Replica::in_memory().unwrap();
    replica.write(&[new_task("An account's task")]).unwrap();
    assert!(matches!(replica.make_local(), Err(ReplicaError::NotEmpty)));
    assert_eq!(replica.local_profile(), None);
    // Its edit is still queued for its server, as before.
    assert_eq!(replica.queue_len().unwrap(), 1);
}

#[test]
fn the_profile_and_the_clock_come_back_when_the_file_is_opened_again() {
    let file = temp_file("reopen");
    let (profile, client, ts) = {
        let mut replica = Replica::open(&file).unwrap();
        let profile = replica.make_local().unwrap();
        replica.write(&[new_task("Kept")]).unwrap();
        let ts = replica.records().unwrap()[0].0.field_ts["title"].clone();
        (profile, replica.client_id().to_string(), ts)
    };
    let mut replica = Replica::open(&file).unwrap();
    assert_eq!(replica.local_profile(), Some(&profile));
    assert_eq!(replica.client_id(), client);
    replica
        .write(&[Write::Change {
            entity_type: "task".into(),
            entity_id: TASK.into(),
            fields: fields(json!({ "title": "Kept, later" })),
        }])
        .unwrap();
    let later = replica.records().unwrap()[0].0.field_ts["title"].clone();
    assert!(later > ts, "the clock goes on after the stored timestamps");
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}
