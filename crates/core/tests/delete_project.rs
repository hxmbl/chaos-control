//! Delete project (STRM-991/997): deletes across core.db and project DB dir,
//! refuses last project, and leaves other projects / repo files untouched.

use chaos_core::{store::Store, types::*};
use std::fs;

fn tmp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "chaos-delete-{name}-{}-{}",
        std::process::id(),
        name.len()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn pid(n: u8) -> ProjectId {
    ProjectId::parse(&format!("00000000-0000-0000-0000-00000000000{n}")).unwrap()
}

fn seed_project(store: &mut Store, id: &ProjectId, name: &str) {
    let now: Millis = 1_000_000;
    store.ensure_project(id, name, None, now).unwrap();
    store.ensure_channel(id, "main", now).unwrap();
}

#[test]
fn delete_one_of_two_populated_projects_keeps_other_and_repo_files() {
    let data = tmp("two");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    let p2 = pid(2);
    seed_project(&mut store, &p1, "One");
    seed_project(&mut store, &p2, "Two");

    // A repo file inside the data dir that is NOT project DB data.
    let repo_file = data.join("repo-note.txt");
    fs::write(&repo_file, "keep me").unwrap();

    let p1_dir = data.join("Projects").join(p1.to_string());
    let p2_dir = data.join("Projects").join(p2.to_string());
    assert!(p1_dir.exists());
    assert!(p2_dir.exists());

    let gone = store.delete_project(&p1).unwrap();
    assert!(gone.is_some(), "target project should be deleted");
    assert!(!p1_dir.exists(), "deleted project DB dir removed");
    assert!(p2_dir.exists(), "other project DB dir untouched");
    assert!(store.project(&p1).unwrap().is_none());
    let p2_row = store.project(&p2).unwrap().expect("other project remains");
    assert_eq!(p2_row.name.as_ref(), "Two");
    assert!(
        store.channel_in_project(&p2, "main").unwrap().is_some(),
        "other project's channels remain"
    );
    assert_eq!(fs::read_to_string(&repo_file).unwrap(), "keep me");
}

#[test]
fn delete_last_project_is_refused_and_data_untouched() {
    let data = tmp("last");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    seed_project(&mut store, &p1, "Only");
    let p1_dir = data.join("Projects").join(p1.to_string());

    let err = store.delete_project(&p1).unwrap_err().to_string();
    assert!(err.contains("last project"), "{err}");
    assert!(p1_dir.exists(), "last project data must remain");
    assert!(store.project(&p1).unwrap().is_some());
}

#[test]
fn delete_active_project_among_two_keeps_other() {
    let data = tmp("active");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    let p2 = pid(2);
    seed_project(&mut store, &p1, "Active");
    seed_project(&mut store, &p2, "Other");

    // delete the "active" one (p1) while p2 exists
    let gone = store.delete_project(&p1).unwrap();
    assert!(gone.is_some());
    assert!(store.project(&p1).unwrap().is_none());
    assert!(store.project(&p2).unwrap().is_some());
    assert!(store.channel_in_project(&p2, "main").unwrap().is_some());
}
