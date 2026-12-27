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
fn delete_project_reports_cleanup_error_after_catalog_removal() {
    let data = tmp("cleanup-error");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    let p2 = pid(2);
    seed_project(&mut store, &p1, "One");
    seed_project(&mut store, &p2, "Two");
    let channel = store.channel_in_project(&p1, "main").unwrap().unwrap().id;

    // Replace the project DB directory with a regular file so remove_dir_all
    // fails after the catalog rows have already been deleted.
    let p1_dir = data.join("Projects").join(p1.to_string());
    fs::remove_dir_all(&p1_dir).unwrap();
    fs::write(&p1_dir, "not a directory").unwrap();

    let deleted = store
        .delete_project(&p1)
        .unwrap()
        .expect("catalog deletion should commit");
    assert_eq!(deleted.channels, vec![channel]);
    let err = deleted
        .cleanup_error
        .expect("filesystem cleanup failure must be reported");
    assert!(
        err.contains("failed to remove project data"),
        "unexpected error: {err}"
    );
    assert!(store.project(&p1).unwrap().is_none());
    assert!(store.project(&p2).unwrap().is_some());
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

#[test]
fn delete_project_retains_channels_and_defers_cleanup_error() {
    let data = tmp("cleanup");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    let p2 = pid(2);
    seed_project(&mut store, &p1, "One");
    seed_project(&mut store, &p2, "Two");
    let channel = store.channel_in_project(&p1, "main").unwrap().unwrap().id;

    // Replace the project DB directory with a regular file so remove_dir_all
    // fails after the catalog rows have already been deleted.
    let p1_dir = data.join("Projects").join(p1.to_string());
    fs::remove_dir_all(&p1_dir).unwrap();
    fs::write(&p1_dir, "not a directory").unwrap();

    let mut seen_in_callback: Option<Vec<ChannelId>> = None;
    let mut still_in_catalog = false;
    let core_db = data.join("core.db");
    let deleted = store
        .delete_project_with(&p1, |channels| {
            // The host closes its broker gate in this callback, before the
            // catalog deletion takes effect.
            seen_in_callback = Some(channels.to_vec());
            let conn = rusqlite::Connection::open(&core_db).unwrap();
            still_in_catalog = conn
                .query_row(
                    "SELECT COUNT(*) FROM projects WHERE id = ?1",
                    [p1.as_str()],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
                == 1;
        })
        .unwrap()
        .expect("catalog deletion should still happen");
    assert!(
        still_in_catalog,
        "callback must run before catalog deletion"
    );
    assert_eq!(seen_in_callback, Some(vec![channel]));
    assert_eq!(deleted.channels, vec![channel]);
    let error = deleted
        .cleanup_error
        .expect("filesystem cleanup failure must be returned");
    assert!(
        error.contains("failed to remove project data"),
        "unexpected error: {error}"
    );
    assert!(store.project(&p1).unwrap().is_none());
    assert!(store.project(&p2).unwrap().is_some());
}

#[test]
fn failed_catalog_delete_keeps_channel_list_for_retry() {
    let data = tmp("retry");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    let p2 = pid(2);
    seed_project(&mut store, &p1, "One");
    seed_project(&mut store, &p2, "Two");
    let channel = store.channel_in_project(&p1, "main").unwrap().unwrap().id;
    let core_db = data.join("core.db");
    {
        let conn = rusqlite::Connection::open(&core_db).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_project_delete BEFORE DELETE ON projects
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
        )
        .unwrap();
    }

    let err = store.delete_project(&p1).unwrap_err().to_string();
    assert!(err.contains("forced failure"), "unexpected error: {err}");
    assert!(
        store.project(&p1).unwrap().is_some(),
        "catalog row must remain after a failed delete"
    );
    let channels_after_failure: Vec<ChannelId> = store
        .channels_in_project(&p1)
        .unwrap()
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(
        channels_after_failure,
        vec![channel],
        "retry must still see the project's channels"
    );

    {
        let conn = rusqlite::Connection::open(&core_db).unwrap();
        conn.execute_batch("DROP TRIGGER fail_project_delete;")
            .unwrap();
    }

    let mut seen: Option<Vec<ChannelId>> = None;
    let deleted = store
        .delete_project_with(&p1, |channels| seen = Some(channels.to_vec()))
        .unwrap()
        .expect("retry should delete once the catalog no longer fails");
    assert_eq!(seen, Some(vec![channel]));
    assert_eq!(deleted.channels, vec![channel]);
    assert!(deleted.cleanup_error.is_none());
    assert!(store.project(&p1).unwrap().is_none());
    assert!(store.project(&p2).unwrap().is_some());
}

#[test]
fn delete_project_removes_its_scoped_mode_overrides() {
    use chaos_core::execution_mode::{ExecutionMode, ModeChange, ModeScope};

    let data = tmp("modes");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    let p2 = pid(2);
    seed_project(&mut store, &p1, "One");
    seed_project(&mut store, &p2, "Two");
    let now: Millis = 1_000_000;
    let p1_channel = store.channel_in_project(&p1, "main").unwrap().unwrap().id;
    let p2_channel = store.channel_in_project(&p2, "main").unwrap().unwrap().id;

    // A dead project's override must not revive when the folder reopens:
    // the project id is reused from .chaos/project.toml.
    store
        .set_mode_override(
            ModeScope::Project,
            p1.as_str(),
            Some(ExecutionMode::Yolo),
            "hx",
            now,
        )
        .unwrap();
    store
        .set_mode_override(
            ModeScope::Chat,
            &p1_channel.to_string(),
            Some(ExecutionMode::Yolo),
            "hx",
            now,
        )
        .unwrap();
    // The other project's overrides survive the deletion. Both a project-
    // scoped and a chat-scoped row are seeded so the preservation assertion
    // also detects an implementation that deletes every chat-scoped override.
    store
        .set_mode_override(
            ModeScope::Project,
            p2.as_str(),
            Some(ExecutionMode::AcceptEdits),
            "hx",
            now,
        )
        .unwrap();
    store
        .set_mode_override(
            ModeScope::Chat,
            &p2_channel.to_string(),
            Some(ExecutionMode::Yolo),
            "hx",
            now,
        )
        .unwrap();
    // Audit history is retained even for the deleted project's scopes.
    for (scope, scope_id) in [
        (ModeScope::Project, p1.as_str().to_string()),
        (ModeScope::Chat, p1_channel.to_string()),
    ] {
        store
            .record_mode_change(&ModeChange {
                id: 0,
                scope,
                scope_id,
                old_mode: None,
                new_mode: Some(ExecutionMode::Yolo),
                actor: "hx".into(),
                changed_at: now,
            })
            .unwrap();
    }

    let gone = store.delete_project(&p1).unwrap();
    assert!(gone.is_some());

    let overrides = store.mode_overrides().unwrap();
    assert_eq!(
        overrides.len(),
        2,
        "only the other project's overrides remain: {overrides:?}"
    );
    assert!(
        overrides
            .iter()
            .any(|o| o.scope == ModeScope::Project && o.scope_id == p2.as_str()),
        "p2 project override must survive: {overrides:?}"
    );
    assert!(
        overrides
            .iter()
            .any(|o| o.scope == ModeScope::Chat && o.scope_id == p2_channel.to_string()),
        "p2 chat override must survive: {overrides:?}"
    );
    let changes = store.mode_changes().unwrap();
    assert_eq!(changes.len(), 2, "audit rows must survive: {changes:?}");
    assert!(changes.iter().any(|c| c.scope_id == p1.as_str()));
    assert!(changes.iter().any(|c| c.scope_id == p1_channel.to_string()));
}

#[test]
fn forget_ineligible_project_does_not_invoke_callback() {
    let data = tmp("forget-ineligible");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    let p2 = pid(2);
    // p1 has a root_path set, so it is NOT forgettable (root_path IS NULL required).
    store
        .ensure_project(&p1, "One", Some("/some/folder"), 1_000_000)
        .unwrap();
    store.ensure_channel(&p1, "main", 1_000_000).unwrap();
    seed_project(&mut store, &p2, "Two");

    let mut callback_invoked = false;
    let result = store
        .forget_empty_project_with(&p1, |_channels| {
            callback_invoked = true;
        })
        .unwrap();
    assert!(
        result.is_none(),
        "ineligible project (has root_path) should not be forgotten"
    );
    assert!(
        !callback_invoked,
        "before_delete callback must NOT fire for an ineligible project — its approval channels must stay open"
    );
    assert!(
        store.project(&p1).unwrap().is_some(),
        "project must remain in catalog"
    );
}

#[test]
fn forget_eligible_project_invokes_callback_before_deletion() {
    let data = tmp("forget-eligible");
    let mut store = Store::open(&data).unwrap();
    let p1 = pid(1);
    let p2 = pid(2);
    seed_project(&mut store, &p1, "One");
    seed_project(&mut store, &p2, "Two");
    let channel = store.channel_in_project(&p1, "main").unwrap().unwrap().id;

    let mut seen_in_callback: Option<Vec<ChannelId>> = None;
    let mut still_in_catalog = false;
    let core_db = data.join("core.db");
    let result = store
        .forget_empty_project_with(&p1, |channels| {
            seen_in_callback = Some(channels.to_vec());
            let conn = rusqlite::Connection::open(&core_db).unwrap();
            still_in_catalog = conn
                .query_row(
                    "SELECT COUNT(*) FROM projects WHERE id = ?1",
                    [p1.as_str()],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
                == 1;
        })
        .unwrap();
    assert!(
        still_in_catalog,
        "callback must run before catalog deletion"
    );
    assert_eq!(seen_in_callback, Some(vec![channel]));
    assert!(
        result.is_some(),
        "eligible empty project should be forgotten"
    );
    assert_eq!(result.unwrap(), vec![channel]);
    assert!(store.project(&p1).unwrap().is_none());
    assert!(store.project(&p2).unwrap().is_some());
}
