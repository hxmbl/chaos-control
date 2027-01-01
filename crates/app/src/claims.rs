//! Claim and review state behind the room's message rows (STRM-1021).
//!
//! Core emits [`CoreEvent::Claim`] and [`CoreEvent::Review`] when claims and
//! reviews change; the app folds them into an open claim per message and the
//! reviews bound to that claim episode. The conversation row renders the
//! resulting [`ClaimView`] and offers the local human a release button.

use std::{collections::HashMap, sync::Arc};

use chaos_core::{engine::CoreEvent, types as ct};

/// An open claim on one message, as the app tracks it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenClaim {
    claim_id: i64,
    claimant: ct::MemberId,
    claimed_at: ct::Millis,
}

/// A blocked completion's review request (STRM-1019), bound to its claim
/// episode.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredRequest {
    claim_id: Option<i64>,
    claimant: ct::MemberId,
    eligible: Vec<ct::MemberId>,
    claimant_model_known: bool,
}

/// A recorded review bound to its claim episode.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StoredReview {
    claim_id: Option<i64>,
    reviewer: ct::MemberId,
    outcome: ct::ReviewOutcome,
    reviewer_model: Option<Arc<str>>,
    author_model: Option<Arc<str>>,
    note: Option<Arc<str>>,
    created_at: ct::Millis,
}

/// Where an open claim stands, derived from the latest word of each reviewer
/// on the current claim episode (the same rule as the core completion gate).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimStatus {
    /// Open, with no counting approval or blocker yet.
    Claimed,
    /// A reviewer's latest word asks for changes.
    ChangesRequested,
    /// A reviewer's latest word objects to the work.
    Objected,
    /// At least one different-model approval counts and nothing blocks.
    Approved,
}

impl ClaimStatus {
    pub fn label(self) -> &'static str {
        match self {
            ClaimStatus::Claimed => "claimed",
            ClaimStatus::ChangesRequested => "changes requested",
            ClaimStatus::Objected => "objected",
            ClaimStatus::Approved => "approved — ready to complete",
        }
    }
}

/// A review as the claim panel draws it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewView {
    pub reviewer: Arc<str>,
    pub outcome: ct::ReviewOutcome,
    /// "reviewer_model vs author_model" ("unknown" when not identified).
    pub model_pair: Arc<str>,
    pub note: Option<Arc<str>>,
}

/// A blocked completion's review request as the claim panel draws it
/// (STRM-1019).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewRequestView {
    /// Eligible different-model reviewers, by display name (empty in the
    /// no-eligible-reviewer and unidentified-claimant cases).
    pub eligible: Vec<Arc<str>>,
    /// False when the claimant's model is unidentified, so no review can count
    /// yet.
    pub claimant_model_known: bool,
}

/// Everything a message row needs to show and act on its claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaimView {
    pub status: ClaimStatus,
    pub claimant: Arc<str>,
    pub claimed_at: ct::Millis,
    pub reviews: Vec<ReviewView>,
    /// The latest blocked-completion request for a different-model review, if
    /// the claimant has hit the gate on this episode (STRM-1019).
    pub request: Option<ReviewRequestView>,
    /// The local human may force-release any open claim.
    pub can_release: bool,
}

impl ClaimView {
    /// The claim panel's one-line review request, if one is outstanding
    /// (STRM-1019). Hidden once a counting approval makes the gate ready.
    pub fn request_line(&self) -> Option<String> {
        if self.status == ClaimStatus::Approved {
            return None;
        }
        let request = self.request.as_ref()?;
        Some(if !request.claimant_model_known {
            "Review requested — the claimant's model isn't identified yet, so no review can count."
                .into()
        } else if request.eligible.is_empty() {
            "Review requested — no eligible different-model reviewer is in this room; a human can complete past the gate."
                .into()
        } else {
            format!(
                "Review requested — awaiting a different-model review from {}.",
                request.eligible.join(", ")
            )
        })
    }
}

/// Claim and review state for the open project's #main channel.
#[derive(Default)]
pub(crate) struct ClaimBoard {
    open: HashMap<ct::MessageId, OpenClaim>,
    reviews: HashMap<ct::MessageId, Vec<StoredReview>>,
    requests: HashMap<ct::MessageId, StoredRequest>,
}

impl ClaimBoard {
    pub(crate) fn clear(&mut self) {
        self.open.clear();
        self.reviews.clear();
        self.requests.clear();
    }

    /// Folds one live claim/review event. Returns the affected core message
    /// when the event belonged to this board.
    pub(crate) fn apply_event(&mut self, event: &CoreEvent) -> Option<ct::MessageId> {
        match event {
            CoreEvent::Claim {
                message,
                member,
                claimed,
                claim_id,
                claimed_at,
                ..
            } => {
                if *claimed {
                    let claim_id = claim_id.unwrap_or(0);
                    let replaced = self
                        .open
                        .get(message)
                        .is_some_and(|open| open.claim_id != claim_id);
                    if replaced {
                        self.reviews.remove(message);
                    }
                    self.open.insert(
                        *message,
                        OpenClaim {
                            claim_id,
                            claimant: *member,
                            claimed_at: *claimed_at,
                        },
                    );
                } else {
                    let matches = self.open.get(message).is_some_and(|open| {
                        // A human force-release names the human as `member`
                        // but carries the held episode's id; without an id
                        // (refusal, member removed) match the holder instead.
                        match claim_id {
                            Some(claim_id) => open.claim_id == *claim_id,
                            None => open.claimant == *member,
                        }
                    });
                    if matches {
                        self.open.remove(message);
                    }
                }
                Some(*message)
            }
            CoreEvent::Review {
                message,
                member,
                outcome,
                reviewer_model,
                author_model,
                note,
                claim_id,
                created_at,
                ..
            } => {
                let stored = StoredReview {
                    claim_id: *claim_id,
                    reviewer: *member,
                    outcome: *outcome,
                    reviewer_model: reviewer_model.clone(),
                    author_model: author_model.clone(),
                    note: note.clone(),
                    created_at: *created_at,
                };
                let reviews = self.reviews.entry(*message).or_default();
                // A snapshot taken after the write can also contain the live
                // event replayed after it; keep one copy.
                let duplicate = reviews.iter().any(|r| {
                    r.claim_id == stored.claim_id
                        && r.reviewer == stored.reviewer
                        && r.outcome == stored.outcome
                        && r.created_at == stored.created_at
                        && r.reviewer_model == stored.reviewer_model
                        && r.author_model == stored.author_model
                        && r.note == stored.note
                });
                if !duplicate {
                    reviews.push(stored);
                }
                Some(*message)
            }
            CoreEvent::ReviewRequested(request) => {
                let open = self.open.get(&request.message)?;
                if request.claim_id.is_some() && request.claim_id != Some(open.claim_id) {
                    return None;
                }
                if request.member != open.claimant {
                    return None;
                }
                self.requests.insert(
                    request.message,
                    StoredRequest {
                        claim_id: request.claim_id,
                        claimant: request.member,
                        eligible: request.eligible.clone(),
                        claimant_model_known: request.claimant_model_known,
                    },
                );
                Some(request.message)
            }
            _ => None,
        }
    }

    /// Replaces the board with a snapshot from core and returns every message
    /// that gained a claim or review.
    pub(crate) fn replace_snapshot(
        &mut self,
        claims: Vec<ct::Claim>,
        reviews: Vec<ct::Review>,
        requests: Vec<chaos_core::engine::ReviewRequest>,
    ) -> Vec<ct::MessageId> {
        self.clear();
        let mut affected = Vec::new();
        for claim in claims {
            affected.push(claim.message);
            self.open.insert(
                claim.message,
                OpenClaim {
                    claim_id: claim.id,
                    claimant: claim.agent,
                    claimed_at: claim.claimed_at,
                },
            );
        }
        for request in requests {
            affected.push(request.message);
            self.requests.insert(
                request.message,
                StoredRequest {
                    claim_id: request.claim_id,
                    claimant: request.member,
                    eligible: request.eligible,
                    claimant_model_known: request.claimant_model_known,
                },
            );
        }
        for review in reviews {
            affected.push(review.target);
            self.reviews
                .entry(review.target)
                .or_default()
                .push(StoredReview {
                    claim_id: review.claim_id,
                    reviewer: review.reviewer,
                    outcome: review.outcome,
                    reviewer_model: review.reviewer_model,
                    author_model: review.author_model,
                    note: review.note,
                    created_at: review.created_at,
                });
        }
        affected.sort_unstable();
        affected.dedup();
        affected
    }

    /// The claim view for one core message, if a claim is open on it.
    pub(crate) fn view(
        &self,
        message: ct::MessageId,
        resolve_name: impl Fn(ct::MemberId) -> Arc<str>,
        can_release: bool,
    ) -> Option<ClaimView> {
        let open = self.open.get(&message)?;
        let reviews: Vec<&StoredReview> = self
            .reviews
            .get(&message)
            .map(|list| {
                list.iter()
                    .filter(|r| r.claim_id == Some(open.claim_id))
                    .collect()
            })
            .unwrap_or_default();
        let status = status_for(&reviews);
        let review_views = reviews
            .iter()
            .map(|review| {
                let reviewer = review.reviewer_model.as_deref().unwrap_or("unknown");
                let author = review.author_model.as_deref().unwrap_or("unknown");
                ReviewView {
                    reviewer: resolve_name(review.reviewer),
                    outcome: review.outcome,
                    model_pair: Arc::from(format!("{reviewer} vs {author}")),
                    note: review.note.clone(),
                }
            })
            .collect();
        let request = self
            .requests
            .get(&message)
            .filter(|request| {
                request.claimant == open.claimant
                    && (request.claim_id.is_none() || request.claim_id == Some(open.claim_id))
            })
            .map(|request| ReviewRequestView {
                eligible: request
                    .eligible
                    .iter()
                    .map(|member| resolve_name(*member))
                    .collect(),
                claimant_model_known: request.claimant_model_known,
            });
        Some(ClaimView {
            status,
            claimant: resolve_name(open.claimant),
            claimed_at: open.claimed_at,
            reviews: review_views,
            request,
            can_release,
        })
    }
}

/// Mirrors the core review gate: each reviewer's latest word on the claim
/// episode counts; an objection or change request blocks completion, and
/// only an approval with both models known and different counts.
fn status_for(reviews: &[&StoredReview]) -> ClaimStatus {
    let mut latest: HashMap<ct::MemberId, &StoredReview> = HashMap::new();
    for review in reviews {
        latest.insert(review.reviewer, review);
    }
    let mut objected = false;
    let mut changes_requested = false;
    let mut approvals = 0usize;
    for review in latest.values() {
        match review.outcome {
            ct::ReviewOutcome::Object => objected = true,
            ct::ReviewOutcome::RequestChanges => changes_requested = true,
            ct::ReviewOutcome::Approve => {
                let counts = matches!(
                    (&review.reviewer_model, &review.author_model),
                    (Some(reviewer), Some(author)) if reviewer != author
                );
                if counts {
                    approvals += 1;
                }
            }
        }
    }
    if objected {
        ClaimStatus::Objected
    } else if changes_requested {
        ClaimStatus::ChangesRequested
    } else if approvals > 0 {
        ClaimStatus::Approved
    } else {
        ClaimStatus::Claimed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim_event(message: i64, member: i64, claim_id: i64) -> CoreEvent {
        CoreEvent::Claim {
            channel: ct::ChannelId(1),
            message: ct::MessageId(message),
            member: ct::MemberId(member),
            claimed: true,
            claim_id: Some(claim_id),
            claimed_at: 100,
            model: Some(Arc::from("model-a")),
        }
    }

    fn release_event(message: i64, member: i64, claim_id: Option<i64>) -> CoreEvent {
        CoreEvent::Claim {
            channel: ct::ChannelId(1),
            message: ct::MessageId(message),
            member: ct::MemberId(member),
            claimed: false,
            claim_id,
            claimed_at: 0,
            model: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn review_event(
        message: i64,
        reviewer: i64,
        outcome: ct::ReviewOutcome,
        reviewer_model: Option<&str>,
        author_model: Option<&str>,
        note: Option<&str>,
        claim_id: i64,
        created_at: ct::Millis,
    ) -> CoreEvent {
        CoreEvent::Review {
            channel: ct::ChannelId(1),
            message: ct::MessageId(message),
            member: ct::MemberId(reviewer),
            outcome,
            reviewer_model: reviewer_model.map(Arc::from),
            author_model: author_model.map(Arc::from),
            note: note.map(Arc::from),
            claim_id: Some(claim_id),
            created_at,
        }
    }

    fn name(member: ct::MemberId) -> Arc<str> {
        Arc::from(format!("member-{}", member.0))
    }

    #[test]
    fn claim_and_reviews_fold_into_a_stateful_view() {
        let mut board = ClaimBoard::default();
        board.apply_event(&claim_event(7, 2, 11));
        let view = board.view(ct::MessageId(7), name, true).unwrap();
        assert_eq!(view.status, ClaimStatus::Claimed);
        assert_eq!(&*view.claimant, "member-2");
        assert_eq!(view.claimed_at, 100);
        assert!(view.can_release);
        assert!(view.reviews.is_empty());

        // Same-model approval is recorded but does not satisfy the gate.
        board.apply_event(&review_event(
            7,
            3,
            ct::ReviewOutcome::Approve,
            Some("model-a"),
            Some("model-a"),
            Some("same model"),
            11,
            200,
        ));
        let view = board.view(ct::MessageId(7), name, true).unwrap();
        assert_eq!(view.status, ClaimStatus::Claimed);
        assert_eq!(view.reviews.len(), 1);
        assert_eq!(&*view.reviews[0].reviewer, "member-3");
        assert_eq!(&*view.reviews[0].model_pair, "model-a vs model-a");
        assert_eq!(view.reviews[0].note.as_deref(), Some("same model"));

        // A different-model approval reaches the ready-to-complete state.
        board.apply_event(&review_event(
            7,
            3,
            ct::ReviewOutcome::Approve,
            Some("model-b"),
            Some("model-a"),
            Some("lgtm"),
            11,
            400,
        ));
        let view = board.view(ct::MessageId(7), name, true).unwrap();
        assert_eq!(view.status, ClaimStatus::Approved);
        assert_eq!(&*view.reviews[1].model_pair, "model-b vs model-a");

        // The reviewer's latest word replaces their earlier approval.
        board.apply_event(&review_event(
            7,
            3,
            ct::ReviewOutcome::RequestChanges,
            Some("model-b"),
            Some("model-a"),
            None,
            11,
            500,
        ));
        assert_eq!(
            board.view(ct::MessageId(7), name, true).unwrap().status,
            ClaimStatus::ChangesRequested
        );

        // Objection wins over a change request until superseded.
        board.apply_event(&review_event(
            7,
            4,
            ct::ReviewOutcome::Object,
            Some("model-c"),
            Some("model-a"),
            None,
            11,
            600,
        ));
        assert_eq!(
            board.view(ct::MessageId(7), name, true).unwrap().status,
            ClaimStatus::Objected
        );

        // Release removes the card.
        board.apply_event(&release_event(7, 2, Some(11)));
        assert!(board.view(ct::MessageId(7), name, true).is_none());

        // A human force-release names the human, not the holder, but carries
        // the episode id, so it still clears the right claim.
        board.apply_event(&claim_event(7, 2, 12));
        board.apply_event(&release_event(7, 99, Some(12)));
        assert!(board.view(ct::MessageId(7), name, true).is_none());
    }

    #[test]
    fn reviews_from_an_older_claim_episode_are_not_shown() {
        let mut board = ClaimBoard::default();
        board.apply_event(&claim_event(9, 2, 21));
        board.apply_event(&review_event(
            9,
            3,
            ct::ReviewOutcome::Approve,
            Some("model-b"),
            Some("model-a"),
            None,
            21,
            200,
        ));
        // Reclaim starts a fresh episode: the old review no longer counts or shows.
        board.apply_event(&claim_event(9, 5, 22));
        let view = board.view(ct::MessageId(9), name, true).unwrap();
        assert_eq!(&*view.claimant, "member-5");
        assert_eq!(view.status, ClaimStatus::Claimed);
        assert!(view.reviews.is_empty());
    }

    #[test]
    fn snapshot_hydrates_claims_and_reviews_and_live_events_dedup() {
        let mut board = ClaimBoard::default();
        let claim = ct::Claim {
            id: 31,
            channel: ct::ChannelId(1),
            message: ct::MessageId(4),
            agent: ct::MemberId(2),
            claimed_at: 100,
            worktree_path: None,
            model: Some(Arc::from("model-a")),
            paths: Vec::new(),
            branch: None,
            pr: None,
            merged: None,
        };
        let review = ct::Review {
            channel: ct::ChannelId(1),
            target: ct::MessageId(4),
            author: ct::MemberId(2),
            reviewer: ct::MemberId(3),
            reviewer_model: Some(Arc::from("model-b")),
            author_model: Some(Arc::from("model-a")),
            outcome: ct::ReviewOutcome::Approve,
            note: Some(Arc::from("ship it")),
            created_at: 200,
            claim_id: Some(31),
        };
        let affected = board.replace_snapshot(vec![claim], vec![review], Vec::new());
        assert_eq!(affected, vec![ct::MessageId(4)]);
        let live = review_event(
            4,
            3,
            ct::ReviewOutcome::Approve,
            Some("model-b"),
            Some("model-a"),
            Some("ship it"),
            31,
            200,
        );
        board.apply_event(&live);
        let view = board.view(ct::MessageId(4), name, true).unwrap();
        assert_eq!(view.status, ClaimStatus::Approved);
        assert_eq!(view.reviews.len(), 1, "duplicate replay is ignored");
    }

    fn request_event(
        message: i64,
        member: i64,
        claim_id: i64,
        eligible: Vec<i64>,
        claimant_model_known: bool,
    ) -> CoreEvent {
        CoreEvent::ReviewRequested(chaos_core::engine::ReviewRequest {
            channel: ct::ChannelId(1),
            message: ct::MessageId(message),
            member: ct::MemberId(member),
            claim_id: Some(claim_id),
            eligible: eligible.into_iter().map(ct::MemberId).collect(),
            claimant_model_known,
            created_at: 700,
        })
    }

    #[test]
    fn review_request_shows_in_the_claim_view_for_its_episode() {
        let mut board = ClaimBoard::default();
        board.apply_event(&claim_event(7, 2, 11));
        let view = board.view(ct::MessageId(7), name, true).unwrap();
        assert!(view.request.is_none());
        assert!(view.request_line().is_none());

        // A blocked completion names the eligible different-model reviewers.
        let affected = board.apply_event(&request_event(7, 2, 11, vec![4, 5], true));
        assert_eq!(affected, Some(ct::MessageId(7)));
        let view = board.view(ct::MessageId(7), name, true).unwrap();
        let request = view.request.as_ref().unwrap();
        assert!(request.claimant_model_known);
        assert_eq!(
            request
                .eligible
                .iter()
                .map(|n| n.as_ref())
                .collect::<Vec<_>>(),
            vec!["member-4", "member-5"]
        );
        assert_eq!(
            view.request_line().as_deref(),
            Some("Review requested — awaiting a different-model review from member-4, member-5.")
        );

        // A request for another episode or claimant is ignored.
        board.apply_event(&request_event(7, 3, 11, vec![4], true));
        board.apply_event(&request_event(7, 2, 99, vec![4], true));
        assert_eq!(
            board
                .view(ct::MessageId(7), name, true)
                .unwrap()
                .request
                .unwrap()
                .eligible
                .len(),
            2
        );

        // No eligible reviewer is spelled out; unidentified model too.
        board.apply_event(&request_event(7, 2, 11, Vec::new(), true));
        let line = board
            .view(ct::MessageId(7), name, true)
            .unwrap()
            .request_line()
            .unwrap();
        assert!(
            line.contains("no eligible different-model reviewer"),
            "{line}"
        );
        assert!(
            line.contains("a human can complete past the gate"),
            "{line}"
        );
        board.apply_event(&request_event(7, 2, 11, Vec::new(), false));
        let line = board
            .view(ct::MessageId(7), name, true)
            .unwrap()
            .request_line()
            .unwrap();
        assert!(line.contains("model isn't identified"), "{line}");

        // A counting approval hides the request line; releasing clears it.
        board.apply_event(&review_event(
            7,
            4,
            ct::ReviewOutcome::Approve,
            Some("model-b"),
            Some("model-a"),
            None,
            11,
            800,
        ));
        let view = board.view(ct::MessageId(7), name, true).unwrap();
        assert_eq!(view.status, ClaimStatus::Approved);
        assert!(view.request_line().is_none());
        board.apply_event(&release_event(7, 2, Some(11)));
        board.apply_event(&claim_event(7, 2, 12));
        let view = board.view(ct::MessageId(7), name, true).unwrap();
        assert!(
            view.request.is_none(),
            "a new episode starts with no request"
        );
    }
}
