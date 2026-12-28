//! Signing out with a copy and linking to an account (spec/standalone.md §5,
//! §7), against a scripted server.

use dingen_core::actions::Write;
use dingen_core::api::{ApiError, Transport};
use dingen_core::link::{self, Link, LinkServer, Phase};
use dingen_core::misc::Cursor;
use dingen_core::model::Obj;
use dingen_core::replica::{LinkedBefore, Replica};
use dingen_core::{entities, ids};
use serde_json::{json, Value};
use std::cell::RefCell;

const PERSONAL: &str = "01M83XJ8801W82E44THBXM8WSS";
const SHARED: &str = "01M83XJ8801W82E44THBXM8WST";
const OWNED: &str = "01M83XJ8801W82E44THBXM8WSV";

/// Answers pulls in turn and keeps what was imported.
struct Server {
    pulls: RefCell<Vec<Value>>,
    imported: RefCell<Vec<Value>>,
    seen: RefCell<Vec<String>>,
}

impl Server {
    fn new(pulls: Vec<Value>) -> Server {
        Server {
            pulls: RefCell::new(pulls),
            imported: RefCell::new(vec![]),
            seen: RefCell::new(vec![]),
        }
    }
}

impl Transport for Server {
    fn pull(&self, _cursor: &Cursor) -> Result<Value, ApiError> {
        Ok(self.pulls.borrow_mut().remove(0))
    }

    fn push(&self, changes: &Value, _cursor: &Cursor) -> Result<Value, ApiError> {
        Ok(json!({ "applied": changes.as_array().map_or(0, Vec::len), "duplicates": 0 }))
    }
}

impl LinkServer for Server {
    fn import_merge(&self, file: &[u8]) -> Result<Value, ApiError> {
        self.imported
            .borrow_mut()
            .push(serde_json::from_slice(file).unwrap());
        Ok(json!({ "mode": "merge" }))
    }

    fn today_seen(&self, day: &str) -> Result<(), ApiError> {
        self.seen.borrow_mut().push(day.to_string());
        Ok(())
    }
}

fn fields(value: Value) -> Obj {
    value.as_object().cloned().unwrap()
}

fn task(id: &str, title: &str, ts: &str, deleted: bool) -> Value {
    let mut data = entities::new_entity(
        "task",
        id,
        "2026-03-10T09:00:00.000Z",
        &fields(json!({ "title": title })),
    )
    .unwrap();
    data.insert("deleted".into(), json!(deleted));
    let field_ts: serde_json::Map<String, Value> = data
        .keys()
        .filter(|k| *k != "id")
        .map(|k| (k.clone(), json!(ts)))
        .collect();
    json!({ "entityType": "task", "id": id, "data": data, "fieldTs": field_ts })
}

fn space(id: &str, kind: &str, level: &str, entities: Vec<Value>) -> Value {
    json!({ "id": id, "kind": kind, "level": level, "seq": 3, "changes": [], "entities": entities, "hasMore": false })
}

fn pull(spaces: Vec<Value>) -> Value {
    let cursor: serde_json::Map<String, Value> = spaces
        .iter()
        .map(|s| (s["id"].as_str().unwrap().to_string(), json!(3)))
        .collect();
    json!({ "protocol": 4, "spaces": spaces, "removed": [], "cursor": cursor, "hasMore": false })
}

const TS: &str = "001796115660000:00000:SERVER";

/// An account replica with a task in the personal space, one in a space the
/// user owns, one in someone else's space, and a tombstone.
fn account() -> Replica {
    let mut replica = Replica::in_memory().unwrap();
    // A tombstone stays in a replica when a change deletes a record it has.
    let server = Server::new(vec![pull(vec![
        space(
            PERSONAL,
            "personal",
            "manage",
            vec![
                task("01M83XJA6GPT2FAVXC6RP7S4X1", "Mine", TS, false),
                task("01M83XJA6GPT2FAVXC6RP7S4X4", "Gone", TS, false),
            ],
        ),
        space(
            OWNED,
            "shared",
            "manage",
            vec![task("01M83XJA6GPT2FAVXC6RP7S4X2", "Ours", TS, false)],
        ),
        space(
            SHARED,
            "shared",
            "edit",
            vec![task("01M83XJA6GPT2FAVXC6RP7S4X3", "Theirs", TS, false)],
        ),
    ])]);
    replica.sync(&server).unwrap();
    replica
        .write(&[Write::Change {
            entity_type: "task".into(),
            entity_id: "01M83XJA6GPT2FAVXC6RP7S4X4".into(),
            fields: fields(json!({ "deleted": true })),
        }])
        .unwrap();
    replica
}

fn from() -> LinkedBefore {
    LinkedBefore {
        server: "http://localhost:8183".into(),
        user_id: "01M83XJG2035GE7YC9AMPACXG9".into(),
    }
}

#[test]
fn a_copy_keeps_the_owned_spaces_and_tombstones_and_drops_the_rest() {
    let account = account();
    assert_eq!(account.queue_len().unwrap(), 1, "the delete was not sent");
    let mut copy = Replica::in_memory().unwrap();
    let report = account.copy_to_local(&mut copy, &from()).unwrap();
    assert_eq!((report.kept, report.left_out, report.unsent), (3, 1, true));
    let profile = copy.local_profile().unwrap().clone();
    assert_ne!(copy.client_id(), account.client_id());
    let records = copy.replica_records().unwrap();
    let titles: Vec<&str> = records
        .iter()
        .map(|r| r.data["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Mine", "Ours", "Gone"]);
    assert!(records.iter().all(|r| r.space_id == profile.space_id));
    assert_eq!(copy.linked_before().unwrap(), Some(from()));
    assert_eq!(copy.queue_len().unwrap(), 0);
    // Linked again, a copy sends its tombstones.
    let file = copy
        .link_file("1.0.0-rc.5", "2026-12-28T10:00:00.000Z")
        .unwrap()
        .to_json();
    assert_eq!(file["entities"]["task"].as_array().unwrap().len(), 3);
}

#[test]
fn a_link_goes_through_its_phases_and_ends_with_the_account() {
    let dir = std::env::temp_dir().join(format!("dingen-link-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = dir.join("link.json");

    let mut local = Replica::in_memory().unwrap();
    local.make_local().unwrap();
    let id = ids::ulid();
    local
        .write(&[Write::Create {
            entity_type: "task".into(),
            entity: entities::new_entity(
                "task",
                &id,
                "2026-12-28T10:00:00.000Z",
                &fields(json!({ "title": "Local" })),
            )
            .unwrap(),
        }])
        .unwrap();

    let mut link = Link::start(&state, "http://localhost:8183", "01M83XJG2035GE7YC9AMPACXG9").unwrap();
    let mut target = Replica::in_memory().unwrap();
    let empty = Server::new(vec![pull(vec![space(PERSONAL, "personal", "manage", vec![])])]);
    assert!(
        !link::look(&mut target, &empty).unwrap(),
        "an empty account asks nothing"
    );

    let file = link::link_file_for(
        &local,
        &link,
        "1.0.0-rc.5",
        "2026-12-28T10:00:00.000Z",
        &mut ids::ulid,
    )
    .unwrap();
    assert!(
        local
            .re_ids("http://localhost:8183", "01M83XJG2035GE7YC9AMPACXG9")
            .unwrap()
            .is_empty(),
        "a profile that was always stand-alone keeps its ids"
    );
    let server = Server::new(vec![pull(vec![space(
        PERSONAL,
        "personal",
        "manage",
        vec![task(&id, "Local", TS, false)],
    )])]);
    link::import(&mut link, &server, &file).unwrap();
    assert_eq!(Link::found(&state).unwrap().state.phase, Phase::Importing);
    assert_eq!(
        server.imported.borrow()[0]["entities"]["task"][0]["id"],
        json!(id)
    );

    // Interrupted here, a restart finds the state and sends again.
    let mut again = Link::found(&state).unwrap();
    link::switch(&mut again, &mut target, &server, Some("2026-12-28")).unwrap();
    assert_eq!(Link::found(&state).unwrap().state.phase, Phase::Switching);
    assert_eq!(server.seen.borrow().as_slice(), ["2026-12-28"]);
    assert_eq!(
        target
            .account()
            .unwrap()
            .task(&id)
            .map(|t| t.title.clone())
            .as_deref(),
        Some("Local")
    );
    again.end().unwrap();
    assert!(Link::found(&state).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

fn state_file(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dingen-link-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("link.json")
}

fn ids_of(file: &Value) -> Vec<String> {
    file["entities"]["task"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap().to_string())
        .collect()
}

const OTHER: &str = "01M83XJG2035GE7YC9AMPACXZZ";

#[test]
fn a_copy_keeps_its_new_ids_per_account_until_the_profile_goes() {
    let mut copy = Replica::in_memory().unwrap();
    account().copy_to_local(&mut copy, &from()).unwrap();
    let old: Vec<String> = copy
        .replica_records()
        .unwrap()
        .iter()
        .map(|r| r.id.clone())
        .collect();

    // First link to another account on the same server: new ids, in the
    // file only, and the map in the profile.
    let path = state_file("reid");
    let link = Link::start(&path, "http://localhost:8183/", OTHER).unwrap();
    let first = link::link_file_for(&copy, &link, "v", "t", &mut ids::ulid)
        .unwrap()
        .to_json();
    let tasks = first["entities"]["task"].as_array().unwrap();
    assert_eq!(tasks.len(), 2, "the old tombstone left out");
    assert!(ids_of(&first).iter().all(|id| !old.contains(id)));
    let kept: Vec<String> = copy
        .replica_records()
        .unwrap()
        .iter()
        .map(|r| r.id.clone())
        .collect();
    assert_eq!(kept, old, "the local replica keeps its own ids");
    let map = copy.re_ids("http://localhost:8183", OTHER).unwrap();
    assert_eq!(map.len(), 2);
    assert!(map.keys().all(|k| k.starts_with("task:")));

    // The link stops (the import may have reached the server); the state goes,
    // the map stays.
    link.end().unwrap();
    assert!(Link::found(&path).is_none());
    assert_eq!(copy.re_ids("http://localhost:8183", OTHER).unwrap(), map);

    // The account holds only this device's data: no question.
    let mine_new = map["task:01M83XJA6GPT2FAVXC6RP7S4X1"].clone();
    let ours_new = map["task:01M83XJA6GPT2FAVXC6RP7S4X2"].clone();
    let mut reached = Replica::in_memory().unwrap();
    reached
        .sync(&Server::new(vec![pull(vec![space(
            PERSONAL,
            "personal",
            "manage",
            vec![
                task(&mine_new, "Mine", TS, false),
                task(&ours_new, "Ours", TS, false),
            ],
        )])]))
        .unwrap();
    let link = Link::start(&path, "http://localhost:8183", OTHER).unwrap();
    assert!(!link::must_ask(&reached, &copy, &link).unwrap());
    let mut more = Replica::in_memory().unwrap();
    more.sync(&Server::new(vec![pull(vec![space(
        PERSONAL,
        "personal",
        "manage",
        vec![
            task(&mine_new, "Mine", TS, false),
            task("01M83XJA6GPT2FAVXC6RP7S4XA", "Not from here", TS, false),
        ],
    )])]))
    .unwrap();
    assert!(
        link::must_ask(&more, &copy, &link).unwrap(),
        "an entity from elsewhere: ask"
    );

    // Since then: a task made, one deleted. The next link names the same
    // entities, adds an id for the new one and deletes the other there too.
    let made = "01M83XJA6GPT2FAVXC6RP7S4X9";
    copy.write(&[
        Write::Create {
            entity_type: "task".into(),
            entity: entities::new_entity(
                "task",
                made,
                "2026-12-28T10:00:00.000Z",
                &fields(json!({ "title": "Later" })),
            )
            .unwrap(),
        },
        Write::Change {
            entity_type: "task".into(),
            entity_id: "01M83XJA6GPT2FAVXC6RP7S4X1".into(),
            fields: fields(json!({ "deleted": true })),
        },
    ])
    .unwrap();
    let second = link::link_file_for(&copy, &link, "v", "t", &mut ids::ulid)
        .unwrap()
        .to_json();
    let second_tasks = second["entities"]["task"].as_array().unwrap();
    assert_eq!(second_tasks.len(), 3);
    let tomb = second_tasks
        .iter()
        .find(|t| t["id"] == json!(mine_new))
        .expect("Mine under its new id");
    assert_eq!(tomb["data"]["deleted"], json!(true));
    assert_eq!(tomb["data"]["id"], json!(mine_new));
    assert!(ids_of(&second).contains(&ours_new));
    let map = copy.re_ids("http://localhost:8183", OTHER).unwrap();
    assert_eq!(map.len(), 3);
    assert!(map.contains_key(&format!("task:{made}")));
    link.end().unwrap();

    // Yet another account: a map of its own; the first stays.
    let third = "01M83XJG2035GE7YC9AMPACXYY";
    let link = Link::start(&path, "http://localhost:8183", third).unwrap();
    let other = link::link_file_for(&copy, &link, "v", "t", &mut ids::ulid)
        .unwrap()
        .to_json();
    assert!(ids_of(&other).iter().all(|id| !ids_of(&second).contains(id)));
    assert_eq!(copy.re_ids("http://localhost:8183", OTHER).unwrap(), map);
    assert_eq!(copy.re_ids("http://localhost:8183", third).unwrap().len(), 2);
    link.end().unwrap();

    // Its own first account, or another server: its own ids, no map.
    for (server, user) in [
        ("http://localhost:8183", from().user_id),
        ("https://elsewhere.example", OTHER.to_string()),
    ] {
        let link = Link::start(&path, server, &user).unwrap();
        let own = link::link_file_for(&copy, &link, "v", "t", &mut ids::ulid)
            .unwrap()
            .to_json();
        let own_ids = ids_of(&own);
        assert_eq!(own_ids.len(), 4, "same ids, with the tombstones");
        assert!(own_ids.iter().filter(|id| *id != made).all(|id| old.contains(id)));
        assert!(copy.re_ids(server, &user).unwrap().is_empty());
        link.end().unwrap();
    }
}

#[test]
fn owner_decides_which_spaces_a_copy_keeps() {
    // A rc.5 server says owner: a manage space the user does not own goes.
    let mut replica = Replica::in_memory().unwrap();
    let mut owned_space = space(
        OWNED,
        "shared",
        "edit",
        vec![task("01M83XJA6GPT2FAVXC6RP7S4X2", "Ours", TS, false)],
    );
    owned_space["owner"] = json!(true);
    let mut managed = space(
        SHARED,
        "shared",
        "manage",
        vec![task("01M83XJA6GPT2FAVXC6RP7S4X3", "Theirs", TS, false)],
    );
    managed["owner"] = json!(false);
    let mut personal = space(
        PERSONAL,
        "personal",
        "manage",
        vec![task("01M83XJA6GPT2FAVXC6RP7S4X1", "Mine", TS, false)],
    );
    personal["owner"] = json!(true);
    replica
        .sync(&Server::new(vec![pull(vec![personal, owned_space, managed])]))
        .unwrap();
    let mut copy = Replica::in_memory().unwrap();
    let report = replica.copy_to_local(&mut copy, &from()).unwrap();
    assert_eq!((report.kept, report.left_out), (2, 1));
    let titles: Vec<String> = copy
        .replica_records()
        .unwrap()
        .iter()
        .map(|r| r.data["title"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(titles, ["Mine", "Ours"]);
}
