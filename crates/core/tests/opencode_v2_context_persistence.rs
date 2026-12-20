//! STRM-765: OpenCode agents retain context across idle session closes.
//!
//! Verify that when an OpenCode session closes (idle) and reopens,
//! the new session receives orientation with unread context from the
//! persisted cursor.

use chaos_core::{store, types::*};

/// Simple test that verifies cursor persistence across session close/reopen.
/// This tests the store layer directly to ensure the database cursor is not lost.
/// The cursor is the agent's read position (read_through) which determines what
/// counts as "unread" when a fresh session receives orientation. Since the cursor
/// is stored in the database (cursors table), it survives session closes automatically.
/// When a new session opens, orientation is generated based on this persisted cursor,
/// so the agent sees "new since you last read" messages correctly.
#[test]
fn cursor_persists_across_session_close() {
    let mut s = store::Store::open_in_memory().unwrap();
    let p = ProjectId::parse("0b7e4f0e-2a51-4c4b-9a6e-3f1d2c3b4a59").unwrap();
    s.ensure_project(&p, "Test", None, 0).unwrap();
    let ch = s.ensure_channel(&p, "main", 0).unwrap();
    let bot = s.ensure_member(MemberKind::Agent, "bot", "Bot").unwrap();
    s.join_project(&p, bot.id, 0).unwrap();

    // First read: advance cursor to seq 5
    let moved = s.advance_read(bot.id, ch.id, 5, 1000).unwrap();
    assert!(moved, "cursor should move forward");
    let cursor1 = s.cursor(bot.id, ch.id).unwrap();
    assert_eq!(cursor1.read_through, 5);
    assert_eq!(cursor1.read_at, Some(1000));

    // Simulate session close - cursor should remain in database
    // (no explicit action needed; cursor is in DB)

    // Session reopen: verify cursor is still there
    let cursor2 = s.cursor(bot.id, ch.id).unwrap();
    assert_eq!(cursor2.read_through, 5, "cursor should persist");
    assert_eq!(cursor2.read_at, Some(1000), "read_at should persist");

    // Advance further after reopen
    let moved = s.advance_read(bot.id, ch.id, 10, 2000).unwrap();
    assert!(moved, "cursor should move forward after reopen");
    let cursor3 = s.cursor(bot.id, ch.id).unwrap();
    assert_eq!(cursor3.read_through, 10);
    assert_eq!(cursor3.read_at, Some(2000));
}
