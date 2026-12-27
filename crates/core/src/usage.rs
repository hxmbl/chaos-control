//! Harness-reported usage, normalised across protocols (STRM-1004).
//!
//! Adapters translate their protocol's usage updates into these plain
//! types; the engine stores the same shapes without knowing which harness
//! produced them. A harness that reports no usage simply emits no events.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::types::{BatchId, Millis};

/// Cumulative session cost as the harness reported it (e.g. `0.045 USD`).
#[derive(Clone, Debug, PartialEq)]
pub struct UsageCost {
    pub amount: f64,
    pub currency: Arc<str>,
}

/// Token counts for one model call or a cumulative total.
///
/// `total_tokens` is required by ACP; the breakdown fields are optional
/// because harnesses may report only a total. `thought_tokens` is part of
/// output and the cached counts are part of input.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub total_tokens: u64,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub thought_tokens: Option<u64>,
    #[serde(default)]
    pub cached_read_tokens: Option<u64>,
    #[serde(default)]
    pub cached_write_tokens: Option<u64>,
}

/// One model's part of a cumulative session total.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelUsage {
    pub model: Arc<str>,
    pub usage: TokenUsage,
}

/// Running total reported with a session usage update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CumulativeUsage {
    #[serde(flatten)]
    pub usage: TokenUsage,
    #[serde(default)]
    pub models: Vec<ModelUsage>,
}

/// A protocol patch field: omitted keeps the stored value, null clears it,
/// a value replaces it (ACP v2's `MaybeUndefined` semantics, also used by
/// v1's cumulative usage field).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FieldUpdate<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

/// Session-level usage snapshot update (ACP `usage_update`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionUsageUpdate {
    /// The model the reported cost/usage belongs to, when the adapter knows.
    pub model: FieldUpdate<Arc<str>>,
    /// Tokens currently in context.
    pub used_tokens: FieldUpdate<u64>,
    /// Context window size in tokens.
    pub context_size: FieldUpdate<u64>,
    /// Cumulative session cost.
    pub cost: FieldUpdate<UsageCost>,
    /// Running token total for the session.
    pub cumulative: FieldUpdate<CumulativeUsage>,
}

/// One reported model call (ACP `token_usage`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCallUsage {
    /// The turn the call happened in, when known.
    pub turn: Option<BatchId>,
    /// The model that processed these tokens, when reported.
    pub model: Option<Arc<str>>,
    pub usage: TokenUsage,
}

/// Stored session-level usage snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionUsage {
    pub model: Option<Arc<str>>,
    pub used_tokens: Option<u64>,
    pub context_size: Option<u64>,
    pub cost: Option<UsageCost>,
    pub cumulative: Option<CumulativeUsage>,
    pub updated_at: Millis,
}

/// Stored model-call usage row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCallUsageRecord {
    pub id: i64,
    pub turn: Option<BatchId>,
    pub model: Option<Arc<str>>,
    pub usage: TokenUsage,
    pub recorded_at: Millis,
}

impl SessionUsageUpdate {
    /// Applies this patch to a stored snapshot, preserving fields the update
    /// leaves unchanged.
    pub fn apply(&self, current: Option<SessionUsage>, now: Millis) -> SessionUsage {
        let mut next = current.unwrap_or(SessionUsage {
            model: None,
            used_tokens: None,
            context_size: None,
            cost: None,
            cumulative: None,
            updated_at: now,
        });
        apply_field(&mut next.model, &self.model);
        apply_field(&mut next.used_tokens, &self.used_tokens);
        apply_field(&mut next.context_size, &self.context_size);
        apply_field(&mut next.cost, &self.cost);
        apply_field(&mut next.cumulative, &self.cumulative);
        next.updated_at = now;
        next
    }
}

fn apply_field<T: Clone>(slot: &mut Option<T>, update: &FieldUpdate<T>) {
    match update {
        FieldUpdate::Unchanged => {}
        FieldUpdate::Clear => *slot = None,
        FieldUpdate::Set(value) => *slot = Some(value.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_leaves_omitted_fields_and_clears_null_fields() {
        let mut update = SessionUsageUpdate {
            model: FieldUpdate::Set(Arc::from("gpt-x")),
            used_tokens: FieldUpdate::Set(100),
            context_size: FieldUpdate::Set(200_000),
            cost: FieldUpdate::Set(UsageCost {
                amount: 0.25,
                currency: Arc::from("USD"),
            }),
            cumulative: FieldUpdate::Set(CumulativeUsage {
                usage: TokenUsage {
                    total_tokens: 100,
                    ..TokenUsage::default()
                },
                models: vec![ModelUsage {
                    model: Arc::from("gpt-x"),
                    usage: TokenUsage {
                        total_tokens: 100,
                        ..TokenUsage::default()
                    },
                }],
            }),
        };
        let first = update.apply(None, 10);
        assert_eq!(first.model.as_deref(), Some("gpt-x"));
        assert_eq!(first.used_tokens, Some(100));
        assert_eq!(first.cost.as_ref().unwrap().amount, 0.25);

        update.used_tokens = FieldUpdate::Set(120);
        update.cost = FieldUpdate::Clear;
        let second = update.apply(Some(first), 20);
        assert_eq!(second.used_tokens, Some(120));
        assert_eq!(second.context_size, Some(200_000));
        assert!(second.cost.is_none());
        assert_eq!(second.model.as_deref(), Some("gpt-x"));
        assert_eq!(second.updated_at, 20);
    }
}
