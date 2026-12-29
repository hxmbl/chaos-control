//! Room policy: who may wake whom, and how often. Runtime-owned; adapters never
//! see any of this.
//!
//! - **Hop budget.** A message's `hop` is 0 for a human. An agent's post gets
//!   `1 + ` the hop of what woke it, where anything older than the channel's
//!   newest human message counts as 0. So any human message resets the chain.
//!   An agent-authored message with `hop > max_hops` creates no triggers (the
//!   targets show "hop limit" presence).
//! - **Ping-pong damper.** Counts agent-to-agent wakes between the same two
//!   agents that alternate direction. The `max_alternations + 1`-th is
//!   suppressed and the pair is paused silently: no message is posted, the
//!   suppressed target's presence note says why. Plain human chatter does not
//!   reset it (it does reset hops, which is exactly the case the damper exists
//!   for); a human addressing either agent does.
//! - **Rate limit.** A token bucket per agent per channel on agent posts.
//! - **No broadcast tokens for agents.** `@everyone`/`@here`/`@channel` from an
//!   agent are ignored with a note; a human's use wakes every agent without an
//!   obligation.

use std::collections::HashMap;

use crate::types::{ChannelId, MemberId, Millis};

#[derive(Clone, Debug)]
pub struct Policy {
    /// Highest hop that may still wake an agent.
    pub max_hops: u8,
    /// Alternating wakes allowed between two agents before the damper trips.
    pub max_alternations: u32,
    /// `chat_send` posts per minute per agent per channel.
    pub posts_per_minute: u32,
    /// Messages of backfill an agent sees on its first wake in a channel.
    pub join_backfill: u64,
    /// Consecutive failed deliveries before an agent goes red.
    pub max_failures: u32,
    /// Backoff before retrying a delivery that was not accepted, by attempt.
    pub retry_backoff_ms: Vec<Millis>,
    /// A session with no turn for this long is closed (agent goes blue).
    pub idle_close_ms: Millis,
    /// A turn that reports no harness activity for this long is interrupted
    /// and failed once at the deadline (STRM-1075).
    pub turn_deadline_ms: Millis,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            max_hops: 3,
            max_alternations: 10,
            posts_per_minute: 6,
            join_backfill: 20,
            max_failures: 3,
            retry_backoff_ms: vec![1_000, 5_000, 30_000],
            idle_close_ms: 10 * 60 * 1000,
            turn_deadline_ms: 20 * 60 * 1000,
        }
    }
}

impl Policy {
    /// One line naming the room limits agents live under, derived from
    /// this policy so the orientation cannot drift from enforcement
    /// (STRM-1009). `docs/guide.md` states the same defaults in prose;
    /// an integration test keeps the guide in sync with
    /// [`Policy::default`].
    pub fn limits_line(&self) -> String {
        format!(
            "Room limits: agent-to-agent chains stop after {} hops (a human message resets the hop chain); \
             two agents ping-ponging between each other are paused after {} alternating wakes until a human addresses one of them; \
             you can post at most {} messages per minute in this chat — past that, chat_send answers rate_limited with a retry time; \
             and a turn that reports no harness activity for {} is interrupted and failed, so mention the agent again to retry.",
            self.max_hops,
            self.max_alternations,
            self.posts_per_minute,
            self.turn_deadline_label()
        )
    }

    /// The turn deadline in whole minutes, rounded up (never zero), for
    /// presence and room notices ("stopped answering after 20 minutes").
    pub fn turn_deadline_label(&self) -> String {
        let minutes = self
            .turn_deadline_ms
            .saturating_add(59_999)
            .checked_div(60_000)
            .unwrap_or(1)
            .max(1);
        format!("{minutes} minute{}", if minutes == 1 { "" } else { "s" })
    }

    pub fn backoff(&self, attempt: u32) -> Millis {
        let ix = (attempt.max(1) as usize - 1).min(self.retry_backoff_ms.len().saturating_sub(1));
        self.retry_backoff_ms.get(ix).copied().unwrap_or(30_000)
    }
}

/// What the damper says about one agent-to-agent wake.
#[derive(Debug, PartialEq, Eq)]
pub enum Damp {
    Allow,
    /// This wake tripped the damper: suppress it and pause the pair.
    Trip,
    /// The pair is already paused: suppress quietly.
    Paused,
}

#[derive(Default, Debug)]
struct PairState {
    last_from: Option<MemberId>,
    alternations: u32,
    paused: bool,
}

/// In-memory policy state (rebuilt empty on restart, which only ever loosens it).
#[derive(Default, Debug)]
pub struct PolicyState {
    pairs: HashMap<(ChannelId, MemberId, MemberId), PairState>,
    buckets: HashMap<(MemberId, ChannelId), (f64, Millis)>,
}

fn pair_key(channel: ChannelId, a: MemberId, b: MemberId) -> (ChannelId, MemberId, MemberId) {
    if a < b {
        (channel, a, b)
    } else {
        (channel, b, a)
    }
}

impl PolicyState {
    /// Records an agent `from` waking agent `to` and says whether to allow it.
    pub fn agent_wake(
        &mut self,
        policy: &Policy,
        channel: ChannelId,
        from: MemberId,
        to: MemberId,
    ) -> Damp {
        let st = self.pairs.entry(pair_key(channel, from, to)).or_default();
        if st.paused {
            return Damp::Paused;
        }
        let alternates = st.last_from != Some(from);
        let next = if alternates {
            st.alternations + 1
        } else {
            st.alternations.max(1)
        };
        if next > policy.max_alternations {
            st.paused = true;
            return Damp::Trip;
        }
        st.alternations = next;
        st.last_from = Some(from);
        Damp::Allow
    }

    /// A human addressed `agent` in `channel`: forget its ping-pong history.
    /// Lifts every ping-pong pause involving `agent` in `channel`. Returns
    /// the members of the lifted pairs (both sides), without duplicates.
    pub fn human_addressed(&mut self, channel: ChannelId, agent: MemberId) -> Vec<MemberId> {
        let mut lifted = Vec::new();
        self.pairs.retain(|(c, a, b), _| {
            let hit = *c == channel && (*a == agent || *b == agent);
            if hit {
                for m in [*a, *b] {
                    if !lifted.contains(&m) {
                        lifted.push(m);
                    }
                }
            }
            !hit
        });
        lifted
    }

    /// Takes one `chat_send` token, or says how long until one is free.
    pub fn take_post_token(
        &mut self,
        policy: &Policy,
        agent: MemberId,
        channel: ChannelId,
        now: Millis,
    ) -> Result<(), Millis> {
        let cap = policy.posts_per_minute.max(1) as f64;
        let per_ms = cap / 60_000.0;
        let (tokens, at) = self.buckets.entry((agent, channel)).or_insert((cap, now));
        *tokens = (*tokens + (now.saturating_sub(*at)) as f64 * per_ms).min(cap);
        *at = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - *tokens) / per_ms).ceil() as Millis)
        }
    }
}

/// Finds `@handle` tokens. Returns lowercase handles in order of appearance,
/// without duplicates. A handle is letters, digits, `_`, `-` and `.`, and must
/// not be preceded by a word character (so `a@b.com` is not a mention).
pub fn parse_mentions(body: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_')) {
            let start = i + 1;
            let mut end = start;
            while end < chars.len()
                && (chars[end].is_alphanumeric() || matches!(chars[end], '_' | '-' | '.'))
            {
                end += 1;
            }
            // Trailing dots are punctuation ("thanks @claude.").
            while end > start && chars[end - 1] == '.' {
                end -= 1;
            }
            if end > start {
                let h: String = chars[start..end].iter().collect::<String>().to_lowercase();
                if !out.contains(&h) {
                    out.push(h);
                }
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

pub const EVERYONE: &[&str] = &["everyone", "all", "here", "channel"];

/// Longest nickname, in characters.
pub const MAX_NICKNAME_CHARS: usize = 32;

/// Why a nickname's shape was refused (who else holds it is checked
/// against the store).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NicknameShape {
    Empty,
    TooLong,
    /// Not a whole mention token: ASCII letters, digits, `_`, `-` and `.`,
    /// starting with a letter or digit and not ending in `.`.
    NotAToken,
    /// `everyone`, `all`, `here` or `channel`.
    Reserved,
}

impl std::fmt::Display for NicknameShape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NicknameShape::Empty => f.write_str("a nickname can't be empty"),
            NicknameShape::TooLong => {
                write!(f, "a nickname is at most {MAX_NICKNAME_CHARS} characters")
            }
            NicknameShape::NotAToken => f.write_str(
                "a nickname is letters, digits, _, - and . (starting with a letter or digit, not ending in .)",
            ),
            NicknameShape::Reserved => {
                f.write_str("@everyone, @all, @here and @channel can't be nicknames")
            }
        }
    }
}

/// Checks that `nick` (without `@`; a leading `@` is ignored) is something
/// [`parse_mentions`] reads back whole, and is not an `@everyone` word.
/// Returns it trimmed and without the `@`, as typed (case kept).
pub fn check_nickname(nick: &str) -> Result<String, NicknameShape> {
    let nick = nick.trim();
    let nick = nick.strip_prefix('@').unwrap_or(nick);
    if nick.is_empty() {
        return Err(NicknameShape::Empty);
    }
    if nick.chars().count() > MAX_NICKNAME_CHARS {
        return Err(NicknameShape::TooLong);
    }
    let first_ok = nick
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    let chars_ok = nick
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !first_ok || !chars_ok || parse_mentions(&format!("@{nick}")) != [nick.to_lowercase()] {
        return Err(NicknameShape::NotAToken);
    }
    if EVERYONE.contains(&nick.to_lowercase().as_str()) {
        return Err(NicknameShape::Reserved);
    }
    Ok(nick.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_are_parsed_conservatively() {
        assert_eq!(parse_mentions("@claude can you"), vec!["claude"]);
        assert_eq!(
            parse_mentions("hey @Codex-Reviewer and @claude, thanks @claude."),
            vec!["codex-reviewer", "claude"]
        );
        assert!(parse_mentions("mail me at a@b.com").is_empty());
        assert!(parse_mentions("no mentions here @ all").is_empty());
    }

    #[test]
    fn nicknames_must_be_whole_mention_tokens() {
        assert_eq!(check_nickname("Cody"), Ok("Cody".to_string()));
        assert_eq!(check_nickname(" @cx-2.b "), Ok("cx-2.b".to_string()));
        assert_eq!(check_nickname("@"), Err(NicknameShape::Empty));
        assert_eq!(check_nickname("co dy"), Err(NicknameShape::NotAToken));
        assert_eq!(check_nickname("cody."), Err(NicknameShape::NotAToken));
        assert_eq!(check_nickname("-cody"), Err(NicknameShape::NotAToken));
        assert_eq!(check_nickname("cödy"), Err(NicknameShape::NotAToken));
        assert_eq!(check_nickname("Everyone"), Err(NicknameShape::Reserved));
        assert_eq!(check_nickname("here"), Err(NicknameShape::Reserved));
        assert_eq!(check_nickname(&"a".repeat(33)), Err(NicknameShape::TooLong));
    }

    #[test]
    fn damper_trips_after_ten_alternations_and_resets_on_human_address() {
        let p = Policy::default();
        let mut s = PolicyState::default();
        let (c, a, b) = (ChannelId(1), MemberId(1), MemberId(2));
        for i in 0..10 {
            let (from, to) = if i % 2 == 0 { (a, b) } else { (b, a) };
            assert_eq!(s.agent_wake(&p, c, from, to), Damp::Allow);
        }
        assert_eq!(s.agent_wake(&p, c, a, b), Damp::Trip);
        assert_eq!(s.agent_wake(&p, c, b, a), Damp::Paused);
        s.human_addressed(c, b);
        assert_eq!(s.agent_wake(&p, c, a, b), Damp::Allow);
    }

    #[test]
    fn same_direction_repeats_are_not_ping_pong() {
        let p = Policy::default();
        let mut s = PolicyState::default();
        let (c, a, b) = (ChannelId(1), MemberId(1), MemberId(2));
        for _ in 0..10 {
            assert_eq!(s.agent_wake(&p, c, a, b), Damp::Allow);
        }
    }

    #[test]
    fn limits_line_states_the_policy_values() {
        let line = Policy::default().limits_line();
        assert!(line.contains("3 hops"), "{line}");
        assert!(line.contains("10 alternating wakes"), "{line}");
        assert!(line.contains("at most 6 messages per minute"), "{line}");
        assert!(line.contains("rate_limited with a retry time"), "{line}");
        assert!(
            line.contains("a human message resets the hop chain"),
            "{line}"
        );
        // Derived, not hardcoded: a different policy says different numbers.
        let custom = Policy {
            max_hops: 5,
            max_alternations: 7,
            posts_per_minute: 2,
            ..Policy::default()
        }
        .limits_line();
        assert!(custom.contains("5 hops"), "{custom}");
        assert!(custom.contains("7 alternating wakes"), "{custom}");
        assert!(custom.contains("at most 2 messages per minute"), "{custom}");
    }

    #[test]
    fn bucket_allows_six_a_minute() {
        let p = Policy::default();
        let mut s = PolicyState::default();
        let (a, c) = (MemberId(1), ChannelId(1));
        for _ in 0..6 {
            assert!(s.take_post_token(&p, a, c, 0).is_ok());
        }
        let wait = s.take_post_token(&p, a, c, 0).unwrap_err();
        assert_eq!(wait, 10_000);
        assert!(s.take_post_token(&p, a, c, 10_000).is_ok());
    }
}
