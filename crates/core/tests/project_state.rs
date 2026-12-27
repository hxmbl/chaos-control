//! STRM-997: project state-transition regressions.
//!
//! Core-level boundaries the app relies on: project bootstrap/listing,
//! last-project delete guard, archiving/restoring an active project, and
//! switching project context without channel identity leaking.

mod common;

use chaos_core::types::ProjectId;
use common::*;

#[tokio::test]
async fn delete_project_enforces_last_project_boundary() {
    let h = Harness::new().await;
    let first = project_id();

    // Last-project boundary: deleting the only project is refused.
    let err = h.core.delete_project(first.clone()).await.unwrap_err();
    assert!(
        err.contains("last project cannot be deleted"),
        "unexpected error: {err}"
    );
    assert!(h.core.project(first.clone()).await.unwrap().is_some());

    // Add a second project, then delete the original.
    let second = ProjectId::parse("11111111-2222-4333-8444-555555555555").unwrap();
    h.core
        .ensure_project(second.clone(), "Other", None)
        .await
        .unwrap();
    let main = h.core.channel(&second, "main").await.unwrap();
    assert_eq!(main.ordinal, 1);

    let went = h.core.delete_project(first.clone()).await.unwrap();
    assert!(went, "non-last project should delete");
    assert!(h.core.project(first.clone()).await.unwrap().is_none());
    assert!(h.core.project(second.clone()).await.unwrap().is_some());

    // Deleting the now-last project is refused.
    let err = h.core.delete_project(second.clone()).await.unwrap_err();
    assert!(err.contains("last project cannot be deleted"));
    assert!(h.core.project(second).await.unwrap().is_some());
}

#[tokio::test]
async fn archiving_and_unarchiving_project_toggles_archived_state() {
    let h = Harness::new().await;
    let a = project_id();
    let b = ProjectId::parse("22222222-3333-4444-8555-666666666666").unwrap();
    h.core.ensure_project(b.clone(), "B", None).await.unwrap();
    h.core.channel(&b, "main").await.unwrap();

    let changed = h.core.archive_project(a.clone()).await.unwrap();
    assert!(changed);
    let archived = h.core.project(a.clone()).await.unwrap().unwrap();
    assert!(
        archived.archived_at.is_some(),
        "archived project should be marked archived"
    );
    let active_b = h.core.project(b.clone()).await.unwrap().unwrap();
    assert!(active_b.archived_at.is_none());

    let changed = h.core.unarchive_project(a.clone()).await.unwrap();
    assert!(changed);
    let restored = h.core.project(a.clone()).await.unwrap().unwrap();
    assert!(
        restored.archived_at.is_none(),
        "unarchived project should be active"
    );
}

#[tokio::test]
async fn switching_projects_keeps_channel_identity_scoped() {
    let h = Harness::new().await;
    let a = project_id();
    let a_main = h.core.channel(&a, "main").await.unwrap();
    let a_design = h.core.channel(&a, "design").await.unwrap();

    let b = ProjectId::parse("33333333-4444-4555-8666-777777777777").unwrap();
    h.core.ensure_project(b.clone(), "B", None).await.unwrap();
    let b_main = h.core.channel(&b, "main").await.unwrap();
    let b_ops = h.core.channel(&b, "ops").await.unwrap();

    // Names/order must be scoped per project.
    let catalog = h.core.project_catalog().await.unwrap();
    let a_channels = catalog
        .iter()
        .find(|(p, _)| p.id == a)
        .unwrap()
        .1
        .iter()
        .map(|c| (c.id, c.name.as_ref().to_string()))
        .collect::<Vec<_>>();
    let b_channels = catalog
        .iter()
        .find(|(p, _)| p.id == b)
        .unwrap()
        .1
        .iter()
        .map(|c| (c.id, c.name.as_ref().to_string()))
        .collect::<Vec<_>>();

    assert_eq!(
        a_channels,
        vec![(a_main.id, "main".into()), (a_design.id, "design".into())]
    );
    assert_eq!(
        b_channels,
        vec![(b_main.id, "main".into()), (b_ops.id, "ops".into())]
    );
    assert_ne!(a_main.project, b_main.project);

    // Project-scoped channel names don't leak across projects.
    let a_names: Vec<String> = a_channels.iter().map(|(_, n)| n.clone()).collect();
    let b_names: Vec<String> = b_channels.iter().map(|(_, n)| n.clone()).collect();
    assert!(!a_names.iter().any(|n| n == "ops"));
    assert!(!b_names.iter().any(|n| n == "design"));
}
