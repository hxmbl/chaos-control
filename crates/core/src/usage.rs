//! Harness-reported usage, normalised across protocols (STRM-1004).
//!
//! Adapters translate their protocol's usage updates into these plain
//! types; the engine stores the same shapes without knowing which harness
//! produced them. A harness that reports no usage simply emits no events.

use std::{collections::BTreeMap, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::types::{BatchId, ChannelId, MemberId, Millis};

/// Project setting key holding per-agent daily token ceilings, serialized as
/// a JSON object of `member_id -> {tokens, notified_day}` (STRM-1083). Local
/// settings and store rows only: nothing here ever asks a provider for quota.
pub const USAGE_CEILING_KEY: &str = "usage_ceiling_tokens";

/// One hour in milliseconds.
pub const HOUR_MS: Millis = 60 * 60 * 1000;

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

/// One agent's daily token ceiling in a project, plus the local day whose
/// "held" notice was already posted so a held agent notifies once per day
/// (and never twice across a restart, since it lives in `project_settings`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCeiling {
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_day: Option<Millis>,
}

/// One day's spend and session-cumulative token delta for an agent x channel,
/// accumulated from `SessionUsageUpdate` patches in `usage_daily`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DailyUsage {
    pub cost: Option<UsageCost>,
    pub session_delta_tokens: u64,
}

/// One agent's recorded usage in one channel (STRM-1083). Everything is read
/// from local store rows; no provider or network call is ever made.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageSummary {
    pub agent: MemberId,
    pub channel: ChannelId,
    /// Model on the latest session snapshot, else latest model call today.
    pub model: Option<Arc<str>>,
    /// Session cumulative tokens (`cumulative` total, else model calls since
    /// session open).
    pub session_tokens: Option<u64>,
    /// Session cumulative cost, when the harness reported one.
    pub session_cost: Option<UsageCost>,
    pub context_used: Option<u64>,
    pub context_size: Option<u64>,
    pub session_updated_at: Option<Millis>,
    /// Tokens from model calls recorded since local midnight (or the summed
    /// positive `cumulative` deltas today when a harness only reports session
    /// totals and no per-call rows).
    pub today_tokens: u64,
    /// Cost increments recorded today from session cost updates.
    pub today_cost: Option<f64>,
    pub cost_currency: Option<Arc<str>>,
    /// Average burn rate in tokens/hour since the session started (window
    /// damped to at least 5 minutes so a fresh burst doesn't project wildly).
    pub trend_tokens_per_hour: Option<f64>,
    /// Optional per-agent daily token ceiling (`None` = no ceiling).
    pub ceiling_tokens: Option<u64>,
    /// True when `ceiling_tokens` is set and `today_tokens` has reached it.
    pub held_by_ceiling: bool,
}

/// Room-level usage for one channel today and for current sessions, so a
/// night's work has a price on it in the morning (STRM-1083).
#[derive(Clone, Debug, PartialEq)]
pub struct RoomUsageSummary {
    pub channel: ChannelId,
    pub session_tokens: Option<u64>,
    pub session_cost: Option<f64>,
    pub today_tokens: u64,
    pub today_cost: Option<f64>,
    pub cost_currency: Option<Arc<str>>,
    pub active_agents_today: u64,
    pub trend_tokens_per_hour: Option<f64>,
}

/// One agent's combined today's totals in one channel, for room rollups.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TodayTotals {
    pub model_call_tokens: u64,
    pub model_call_count: u64,
    pub session_delta_tokens: u64,
    pub cost: Option<UsageCost>,
}

impl TodayTotals {
    pub fn tokens(&self) -> u64 {
        if self.model_call_count > 0 {
            self.model_call_tokens
        } else {
            self.session_delta_tokens
        }
    }
}

/// Average burn rate since session start, damped to a 5-minute window once at
/// least a minute has elapsed.
pub fn session_trend_tokens_per_hour(tokens: u64, opened_at: Millis, now: Millis) -> Option<f64> {
    let elapsed = now.checked_sub(opened_at)?;
    if elapsed < 60_000 {
        return None;
    }
    let window = elapsed.max(5 * 60_000) as f64;
    Some(tokens as f64 * (HOUR_MS as f64 / window))
}

/// All agent summaries for a channel plus the room totals, for initial load.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelUsageSnapshot {
    pub agents: Vec<UsageSummary>,
    pub room: RoomUsageSummary,
}

/// Inputs for [`summarize_usage`], grouped to keep arguments readable.
pub struct UsageSummaryInputs<'a> {
    pub session: Option<&'a SessionUsage>,
    pub session_opened_at: Option<Millis>,
    pub today_calls: &'a [ModelCallUsageRecord],
    /// Sum of `model_call_usage.total_tokens` since session open (used when
    /// `session.cumulative` is absent).
    pub session_call_tokens: u64,
    pub today_daily: DailyUsage,
    pub ceiling_tokens: Option<u64>,
    pub now: Millis,
}

/// Serializes/deserializes the per-agent ceiling map in `project_settings`.
/// Accepts both `{"3": 5000}` shorthand and the full object form.
pub fn parse_usage_ceilings(raw: Option<&str>) -> BTreeMap<MemberId, UsageCeiling> {
    let mut out = BTreeMap::new();
    let Some(raw) = raw else {
        return out;
    };
    let Ok(map) = serde_json::from_str::<BTreeMap<String, serde_json::Value>>(raw) else {
        return out;
    };
    for (key, value) in map {
        // JSON object keys are strings; drop entries whose key is not a
        // member id instead of losing the whole map.
        let Ok(id) = key.parse::<i64>() else {
            continue;
        };
        let member = MemberId(id);
        if let Ok(c) = serde_json::from_value::<UsageCeiling>(value.clone()) {
            out.insert(member, c);
        } else if let Ok(tokens) = serde_json::from_value::<u64>(value) {
            out.insert(
                member,
                UsageCeiling {
                    tokens,
                    notified_day: None,
                },
            );
        }
    }
    out
}

/// Serializes the ceiling map (`None` when empty, which clears the setting).
pub fn serialize_usage_ceilings(map: &BTreeMap<MemberId, UsageCeiling>) -> Option<String> {
    if map.is_empty() {
        None
    } else {
        serde_json::to_string(map).ok()
    }
}

fn local_midnight(secs: libc::time_t, add_days: libc::c_int) -> Option<Millis> {
    #[cfg(unix)]
    {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { !libc::localtime_r(&secs, &mut tm).is_null() } {
            tm.tm_hour = 0;
            tm.tm_min = 0;
            tm.tm_sec = 0;
            tm.tm_mday = tm.tm_mday.saturating_add(add_days);
            tm.tm_isdst = -1;
            let midnight = unsafe { libc::mktime(&mut tm) };
            if midnight >= 0 {
                return Some((midnight as Millis) * 1000);
            }
        }
        let _ = add_days;
        None
    }
    #[cfg(not(unix))]
    {
        let _ = (secs, add_days);
        None
    }
}

/// Local midnight (start of the local calendar day) for `now` in ms. Uses the
/// process's local timezone on unix; falls back to UTC midnight elsewhere.
pub fn local_day_start_ms(now: Millis) -> Millis {
    let secs = (now / 1000).min(i64::MAX as u64) as libc::time_t;
    local_midnight(secs, 0).unwrap_or_else(|| now - (now % (24 * HOUR_MS)))
}

/// Start of the next local calendar day strictly after `now` (for scheduling
/// a held agent's recheck when the daily ceiling resets).
pub fn next_local_day_start_ms(now: Millis) -> Millis {
    let secs = (now / 1000).min(i64::MAX as u64) as libc::time_t;
    if let Some(next) = local_midnight(secs, 1).filter(|n| *n > now) {
        return next;
    }
    let mut next = local_day_start_ms(now) + 24 * HOUR_MS;
    while next <= now {
        next += 24 * HOUR_MS;
    }
    next
}

/// Builds an agent's usage summary from store rows. Pure: no clock, database
/// or network access.
pub fn summarize_usage(
    agent: MemberId,
    channel: ChannelId,
    input: &UsageSummaryInputs<'_>,
) -> UsageSummary {
    let today_tokens = if input.today_calls.is_empty() {
        input.today_daily.session_delta_tokens
    } else {
        input
            .today_calls
            .iter()
            .map(|c| c.usage.total_tokens)
            .fold(0u64, u64::saturating_add)
    };
    let model = input
        .session
        .and_then(|s| s.model.clone())
        .or_else(|| input.today_calls.iter().rev().find_map(|c| c.model.clone()));
    let session_tokens = input
        .session
        .and_then(|s| s.cumulative.as_ref().map(|c| c.usage.total_tokens))
        .or_else(|| (input.session_call_tokens > 0).then_some(input.session_call_tokens));
    // Trend since session start: tokens so far over elapsed session time.
    let trend_tokens_per_hour = session_tokens.and_then(|tokens| {
        input
            .session_opened_at
            .and_then(|opened| session_trend_tokens_per_hour(tokens, opened, input.now))
    });
    let ceiling_tokens = input.ceiling_tokens;
    let held_by_ceiling = ceiling_tokens.is_some_and(|cap| today_tokens >= cap);
    UsageSummary {
        agent,
        channel,
        model,
        session_tokens,
        session_cost: input.session.and_then(|s| s.cost.clone()),
        context_used: input.session.and_then(|s| s.used_tokens),
        context_size: input.session.and_then(|s| s.context_size),
        session_updated_at: input.session.map(|s| s.updated_at),
        today_tokens,
        today_cost: input.today_daily.cost.as_ref().map(|c| c.amount),
        cost_currency: input
            .today_daily
            .cost
            .as_ref()
            .map(|c| c.currency.clone())
            .or_else(|| {
                input
                    .session
                    .and_then(|s| s.cost.as_ref().map(|c| c.currency.clone()))
            }),
        trend_tokens_per_hour,
        ceiling_tokens,
        held_by_ceiling,
    }
}

/// `842` -> `"842"`, `12_300` -> `"12.3k"`, `1_200_000` -> `"1.2M"`.
pub fn format_tokens_compact(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 100_000 {
        format!("{:.0}k", n as f64 / 1e3)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

/// Formats a cost with its currency symbol when known (`$0.42`), keeping small
/// nonzero amounts legible (`$0.004` rather than `$0.00`).
pub fn format_cost_compact(amount: f64, currency: &str) -> String {
    let num = if amount == 0.0 {
        "0.00".to_string()
    } else if amount.abs() < 0.01 {
        format!("{amount:.3}")
    } else {
        format!("{amount:.2}")
    };
    if currency.eq_ignore_ascii_case("USD") {
        format!("${num}")
    } else {
        format!("{num} {currency}")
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

    fn call(tokens: u64, recorded_at: Millis, model: &str) -> ModelCallUsageRecord {
        ModelCallUsageRecord {
            id: 1,
            turn: None,
            model: Some(Arc::from(model)),
            usage: TokenUsage {
                total_tokens: tokens,
                ..TokenUsage::default()
            },
            recorded_at,
        }
    }

    #[test]
    fn summary_sums_today_picks_model_and_computes_trend_and_ceiling() {
        let now = 10 * HOUR_MS;
        let opened = now - 10 * 60_000;
        let session = SessionUsage {
            model: Some(Arc::from("gpt-y")),
            used_tokens: Some(40_000),
            context_size: Some(200_000),
            cost: Some(UsageCost {
                amount: 0.75,
                currency: Arc::from("USD"),
            }),
            cumulative: Some(CumulativeUsage {
                usage: TokenUsage {
                    total_tokens: 50_000,
                    ..TokenUsage::default()
                },
                models: vec![],
            }),
            updated_at: now,
        };
        let today = vec![
            call(30_000, now - 10 * 60_000, "gpt-x"),
            call(20_000, now - 5 * 60_000, "gpt-x"),
        ];
        let s = summarize_usage(
            MemberId(2),
            ChannelId(1),
            &UsageSummaryInputs {
                session: Some(&session),
                session_opened_at: Some(opened),
                today_calls: &today,
                session_call_tokens: 50_000,
                today_daily: DailyUsage {
                    cost: Some(UsageCost {
                        amount: 0.25,
                        currency: Arc::from("USD"),
                    }),
                    session_delta_tokens: 50_000,
                },
                ceiling_tokens: Some(40_000),
                now,
            },
        );
        assert_eq!(s.today_tokens, 50_000);
        assert_eq!(s.model.as_deref(), Some("gpt-y"));
        assert_eq!(s.session_tokens, Some(50_000));
        assert_eq!(s.today_cost, Some(0.25));
        assert_eq!(s.context_used, Some(40_000));
        assert!(s.held_by_ceiling);
        // 50_000 tokens since session start 10 minutes ago -> 300_000/hr.
        assert_eq!(s.trend_tokens_per_hour, Some(300_000.0));
    }

    #[test]
    fn summary_without_model_call_rows_falls_back_to_session_delta_tokens() {
        let now = 10 * HOUR_MS;
        let s = summarize_usage(
            MemberId(2),
            ChannelId(1),
            &UsageSummaryInputs {
                session: None,
                session_opened_at: None,
                today_calls: &[],
                session_call_tokens: 0,
                today_daily: DailyUsage {
                    cost: None,
                    session_delta_tokens: 900,
                },
                ceiling_tokens: Some(1_000),
                now,
            },
        );
        assert_eq!(s.today_tokens, 900);
        assert!(s.model.is_none());
        assert!(s.session_tokens.is_none());
        assert!(s.trend_tokens_per_hour.is_none());
        assert!(!s.held_by_ceiling);
    }

    #[test]
    fn ceilings_round_trip_and_accept_integer_shorthand() {
        let mut map = BTreeMap::new();
        map.insert(
            MemberId(3),
            UsageCeiling {
                tokens: 500_000,
                notified_day: Some(123_456),
            },
        );
        map.insert(
            MemberId(7),
            UsageCeiling {
                tokens: 10_000,
                notified_day: None,
            },
        );
        let raw = serialize_usage_ceilings(&map).unwrap();
        assert_eq!(parse_usage_ceilings(Some(&raw)), map);
        assert!(serialize_usage_ceilings(&BTreeMap::new()).is_none());

        let parsed = parse_usage_ceilings(Some(r#"{"3": 5000, "bad": 1}"#));
        assert_eq!(
            parsed.get(&MemberId(3)),
            Some(&UsageCeiling {
                tokens: 5_000,
                notified_day: None
            })
        );
        assert_eq!(parsed.len(), 1);
        assert!(parse_usage_ceilings(Some("not json")).is_empty());
    }

    #[test]
    fn local_day_start_and_next_day_bracket_now() {
        for now in [10 * HOUR_MS, 1_800_000_123_456u64] {
            let start = local_day_start_ms(now);
            let next = next_local_day_start_ms(now);
            assert!(start <= now);
            assert!(
                now - start < 26 * HOUR_MS,
                "local midnight within DST slack"
            );
            assert_eq!(start, local_day_start_ms(start));
            assert!(next > now && next - now <= 26 * HOUR_MS);
        }
    }

    #[test]
    fn compact_formatting_keeps_small_costs_visible() {
        assert_eq!(format_tokens_compact(842), "842");
        assert_eq!(format_tokens_compact(12_345), "12.3k");
        assert_eq!(format_tokens_compact(250_000), "250k");
        assert_eq!(format_tokens_compact(1_200_000), "1.2M");
        assert_eq!(format_cost_compact(0.0, "USD"), "$0.00");
        assert_eq!(format_cost_compact(0.004, "USD"), "$0.004");
        assert_eq!(format_cost_compact(1.2, "USD"), "$1.20");
        assert_eq!(format_cost_compact(1.2, "EUR"), "1.20 EUR");
    }
}
