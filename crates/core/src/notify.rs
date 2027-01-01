//! What an agent receives when it is woken: one plain-text notification that
//! works on every protocol.
//!
//! Context, in priority order: the triggers (up to 6,000 chars each) and their
//! `reply_to` parents, then other unread messages newest first with messages
//! that mention the agent ahead of the rest, until the pick reaches 20
//! messages or 6,000 chars; then back into chronological order. The omitted
//! range is stated so pulling more is one `chat_read` call.
//!
//! Reactions ride along compactly: each message line ends with its reactions
//! (`[👍 @hx @claude · 💀 @claude]`), and reactions added since the agent last
//! read, on messages not shown, get one line of their own. A reaction never
//! wakes anyone, so this is the only way an agent hears about one.

use std::fmt::Write as _;

use crate::{reaction, store::Store, types::*};

pub const MAX_CONTEXT_MESSAGES: usize = 20;
pub const MAX_CONTEXT_CHARS: usize = 6_000;
pub const MAX_BODY_CHARS: usize = 1_500;
/// Handles listed per emoji before "+N".
pub const MAX_REACTORS_SHOWN: usize = 3;
/// Reactions on messages outside the prompt, listed at most.
pub const MAX_OTHER_REACTIONS: usize = 10;

fn author_label(store: &Store, m: &Message) -> String {
    match m.author.and_then(|a| store.member(a).ok().flatten()) {
        Some(who) => format!("{} (@{}, {})", who.name, who.handle, who.kind.as_str()),
        None => "system".into(),
    }
}

fn clip(body: &str, max: usize) -> (String, bool) {
    if body.chars().count() <= max {
        (body.to_string(), false)
    } else {
        (body.chars().take(max).collect::<String>() + "…", true)
    }
}

fn handle(store: &Store, member: MemberId) -> String {
    store
        .member(member)
        .ok()
        .flatten()
        .map_or_else(|| "?".to_string(), |m| format!("@{}", m.handle))
}

/// ` [👍 @hx @claude · 💀 @claude]`, or nothing when there are none.
fn reactions_suffix(store: &Store, message: MessageId) -> String {
    let all = store.reactions_on(message).unwrap_or_default();
    if all.is_empty() {
        return String::new();
    }
    let groups: Vec<String> = reaction::group(&all)
        .iter()
        .map(|g| {
            let mut who: Vec<String> = g
                .members
                .iter()
                .take(MAX_REACTORS_SHOWN)
                .map(|m| handle(store, *m))
                .collect();
            if g.members.len() > MAX_REACTORS_SHOWN {
                who.push(format!("+{}", g.members.len() - MAX_REACTORS_SHOWN));
            }
            format!("{} {}", g.emoji, who.join(" "))
        })
        .collect();
    format!(" [{}]", groups.join(" · "))
}

fn line(store: &Store, m: &Message, max: usize) -> String {
    let (body, cut) = clip(&m.body, max);
    let reply = m.reply_to.map(|r| format!(" ↩ id:{r}")).unwrap_or_default();
    let cut = if cut {
        format!(" [truncated; chat_read around={} for all of it]", m.id)
    } else {
        String::new()
    };
    let stance = match m.origin {
        Origin::Refusal => " [refused]",
        Origin::Dissent => " [dissent]",
        _ => "",
    };
    format!(
        "#{} id:{}{}{} {}: {}{}{}",
        m.seq,
        m.id,
        reply,
        stance,
        author_label(store, m),
        body,
        cut,
        reactions_suffix(store, m.id)
    )
}

/// The turn prompt for one batch. `answers` is which reactions answer a ping
/// for this agent (named in the "you owe a reply" line).
pub fn compose(
    store: &Store,
    agent: MemberId,
    channel: ChannelId,
    batch: BatchId,
    window_to: Seq,
    answers: &reaction::PingAnswers,
) -> rusqlite::Result<String> {
    let ch = store.channel(channel)?.map(|c| c.name).unwrap_or_default();
    let cursor = store.cursor(agent, channel)?;
    let triggers = store.batch_triggers(batch)?;
    let mut trigger_msgs = Vec::new();
    for t in &triggers {
        if let Some(m) = store.message(t.id.message)? {
            trigger_msgs.push((t.clone(), m));
        }
    }

    // Pick context.
    let mut picked: Vec<Message> = Vec::new();
    let mut chars = 0usize;
    let push = |m: Message, picked: &mut Vec<Message>, chars: &mut usize| {
        if !picked.iter().any(|p| p.id == m.id) {
            *chars += m.body.len().min(MAX_BODY_CHARS);
            picked.push(m);
        }
    };
    for (_, m) in &trigger_msgs {
        push(m.clone(), &mut picked, &mut chars);
    }
    for (_, m) in &trigger_msgs {
        if let Some(p) = m.reply_to.and_then(|r| store.message(r).ok().flatten()) {
            push(p, &mut picked, &mut chars);
        }
    }
    let unread_from = cursor.read_through;
    let unread = store.messages_between(channel, unread_from, window_to, 10_000)?;
    let unread_total = unread.len();
    // Unread that mention this agent first, then the rest, newest first.
    let (mine, rest): (Vec<_>, Vec<_>) = unread
        .into_iter()
        .rev()
        .partition(|m| m.mentions.contains(&agent));
    for m in mine.into_iter().chain(rest) {
        if picked.len() >= MAX_CONTEXT_MESSAGES || chars >= MAX_CONTEXT_CHARS {
            break;
        }
        push(m, &mut picked, &mut chars);
    }
    picked.sort_by_key(|m| m.seq);
    let shown_unread = picked
        .iter()
        .filter(|m| m.seq > unread_from && m.seq <= window_to)
        .count();
    let omitted = unread_total.saturating_sub(shown_unread);

    let mut out = String::new();
    let who: Vec<String> = trigger_msgs
        .iter()
        .map(|(t, m)| {
            let how = match t.reason {
                WakeReason::Mention => "mentioned you",
                WakeReason::ReplyToMe => "replied to you",
                WakeReason::Everyone => "pinged @everyone/@all",
                WakeReason::Broadcast => "posted a message",
                WakeReason::ReviewRequest => "asked you for a review",
            };
            format!("{} {how}", author_label(store, m))
        })
        .collect();
    let _ = writeln!(out, "[chaos-control] #{ch} · {}", who.join("; "));
    if omitted > 0 {
        let first_shown = picked
            .iter()
            .find(|m| m.seq > unread_from)
            .map(|m| m.seq)
            .unwrap_or(window_to);
        let _ = writeln!(
            out,
            "— new since you last read ({shown_unread} of {unread_total} unread shown; older: chat_read after_seq={unread_from} before_seq={first_shown}) —"
        );
    } else {
        let _ = writeln!(out, "— new since you last read —");
    }
    for m in &picked {
        let max = if trigger_msgs.iter().any(|(_, t)| t.id == m.id) {
            4 * MAX_BODY_CHARS
        } else {
            MAX_BODY_CHARS
        };
        let _ = writeln!(out, "{}", line(store, m, max));
    }
    // Reactions since the agent last read, on messages not shown above.
    if let Some(since) = cursor.read_at {
        let shown: Vec<MessageId> = picked.iter().map(|m| m.id).collect();
        let others: Vec<String> = store
            .reactions_since(channel, since, 200)?
            .into_iter()
            .filter(|r| r.member != agent && !shown.contains(&r.message))
            .take(MAX_OTHER_REACTIONS)
            .map(|r| {
                let target = store.message(r.message).ok().flatten();
                let whose = match target.as_ref().and_then(|t| t.author) {
                    Some(a) if a == agent => " (yours)",
                    _ => "",
                };
                let at =
                    target.map_or_else(|| format!("id:{}", r.message), |t| format!("#{}", t.seq));
                format!("{} {} on {at}{whose}", r.emoji, handle(store, r.member))
            })
            .collect();
        if !others.is_empty() {
            let _ = writeln!(out, "Reactions since you last read: {}", others.join("; "));
        }
    }
    let owed: Vec<String> = trigger_msgs
        .iter()
        .filter(|(t, _)| {
            t.reason.is_direct()
                && store.obligation_state(t.id).ok().flatten() == Some(ObligationState::Open)
        })
        .map(|(_, m)| format!("id:{} (#{})", m.id, m.seq))
        .collect();
    if owed.is_empty() {
        let _ = writeln!(
            out,
            "No reply is owed. Post with chat_send only if you have something useful to add."
        );
    } else {
        let react = match answers {
            reaction::PingAnswers::Only(list) if list.is_empty() => "Answer with chat_send (reply_to=<id>); reactions don't answer pings here (👀 means you're on it).".to_string(),
            _ => format!(
                "Answer with chat_send (reply_to=<id>), or react with chat_react if no words are needed ({} answers it; 👀 means you're on it, and other emoji don't answer).",
                answers.describe()
            ),
        };
        let _ = writeln!(
            out,
            "You owe a reply to {}. {react} If you end your turn without answering, the ping is recorded as ignored.",
            owed.join(", ")
        );
        let _ = writeln!(
            out,
            "You may also say no (chat_refuse with your reason) or ignore it: replying, reacting, refusing and ignoring are all fine, and none is required. To ignore it, end your turn without answering."
        );
    }
    Ok(out)
}

/// Re-orientation prompt after a harness context compaction (STRM-1077).
///
/// The agent's earlier conversation was shortened by the harness; this is a
/// runtime instruction (never a chat message, batch, obligation or wake) that
/// rebuilds enough of the thread from the record: with an open claim it
/// carries the claim, its message, worktree/branch/PR and messages since the
/// agent's read cursor; without one it uses the shorter cursor + knowledge
/// form. The knowledge hint names no topics (peer-supplied text).
pub fn reorientation(
    store: &Store,
    agent: MemberId,
    channel: ChannelId,
) -> rusqlite::Result<String> {
    let ch = store.channel(channel)?.map(|c| c.name).unwrap_or_default();
    let cursor = store.cursor(agent, channel)?;
    let head = store.head_seq(channel)?;
    let claim = store
        .open_claims(channel)?
        .into_iter()
        .find(|c| c.agent == agent);
    let knowledge_hint = (|| -> Option<String> {
        let project = store.channel(channel).ok().flatten()?.project;
        let root = store.project(&project).ok().flatten()?.root_path?;
        let root = std::path::absolute(root.as_ref()).ok()?;
        crate::knowledge::hint(&root)
    })();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "[chaos-control] #{ch} · context compacted — your earlier conversation was shortened by the harness, so some of your thread may be lost."
    );
    if let Some(claim) = claim {
        let msg = store.message(claim.message)?;
        let seq = msg.as_ref().map(|m| m.seq).unwrap_or(0);
        let _ = writeln!(out, "Re-orient from the record before continuing:");
        let _ = writeln!(
            out,
            "- Your open claim: #{} id:{} (claim {}).",
            seq, claim.message, claim.id
        );
        if let Some(m) = &msg {
            let (body, _) = clip(&m.body, MAX_BODY_CHARS);
            let _ = writeln!(out, "  Message: {body}");
        }
        if let Some(worktree) = &claim.worktree_path {
            let _ = writeln!(out, "  Worktree: {worktree}");
        }
        if let Some(branch) = &claim.branch {
            let _ = writeln!(out, "  Branch: {branch}");
        }
        if let Some(pr) = &claim.pr {
            let _ = writeln!(out, "  PR: {pr}");
        }
        if !claim.paths.is_empty() {
            let paths: Vec<&str> = claim.paths.iter().map(|p| p.as_ref()).collect();
            let _ = writeln!(out, "  Declared paths: {}", paths.join(", "));
        }
        let since = store.messages_between(channel, cursor.read_through, head, 10)?;
        if !since.is_empty() {
            let _ = writeln!(
                out,
                "Messages since your read cursor (after seq {}):",
                cursor.read_through
            );
            for m in &since {
                let _ = writeln!(out, "{}", line(store, m, 600));
            }
        }
        let _ = writeln!(
            out,
            "Your read cursor is seq {}; the channel head is seq {}. Use chat_read or chat_context for more before acting, and check whether anything already settled.",
            cursor.read_through, head
        );
    } else {
        let _ = writeln!(
            out,
            "You have no open claim. Your read cursor is seq {} (channel head is seq {}). Use chat_read (after_seq={}) to catch up on what you missed, and chat_context for the room roster.",
            cursor.read_through, head, cursor.read_through
        );
    }
    if let Some(hint) = knowledge_hint {
        let _ = writeln!(out, "- {hint}");
    }
    Ok(out)
}

/// Room norms, sent once at the start of a session. `policy` supplies
/// the limits line (STRM-1009), so the numbers agents are told are the
/// numbers the engine enforces.
pub fn orientation(
    store: &Store,
    agent: MemberId,
    channel: ChannelId,
    policy: &crate::policy::Policy,
) -> rusqlite::Result<String> {
    let me = store.member(agent)?;
    let ch = store.channel(channel)?.map(|c| c.name).unwrap_or_default();
    let nicknames = store.nicknames_in(channel)?;
    let aka = |id: MemberId| -> Vec<String> {
        nicknames
            .iter()
            .filter(|(m, _)| *m == id)
            .map(|(_, n)| format!("@{n}"))
            .collect()
    };
    let members: Vec<String> = store
        .members_of(channel)?
        .into_iter()
        .filter(|m| m.id != agent)
        .map(|m| {
            let aka = aka(m.id);
            if aka.is_empty() {
                format!("@{} ({})", m.handle, m.kind.as_str())
            } else {
                format!(
                    "@{} ({}, also {})",
                    m.handle,
                    m.kind.as_str(),
                    aka.join(", ")
                )
            }
        })
        .collect();
    let handle = me.map(|m| m.handle).unwrap_or_default();
    let mine = store.nicknames_of(agent)?;
    let also = if mine.is_empty() {
        String::new()
    } else {
        let list: Vec<String> = mine.iter().map(|n| format!("@{n}")).collect();
        format!(" (nicknames: {})", list.join(", "))
    };
    // STRM-674: a fresh session is a context refresh, so point at
    // any filed project knowledge here — the agent must not need
    // the human (or a chat message) to tell it the notes exist.
    // The hint itself names no topics (peer-supplied text).
    let knowledge_hint = (|| -> Option<String> {
        let project = store.channel(channel).ok().flatten()?.project;
        let root = store.project(&project).ok().flatten()?.root_path?;
        let root = std::path::absolute(root.as_ref()).ok()?;
        crate::knowledge::hint(&root)
    })();
    let mut text = format!(
        "You are @{handle}{also} in #{ch} on Chaos Control, a group chat where humans and agents work things out together. \
Members: {}.\n\
How this room works:\n\
- You speak only through the chaos-control tools: chat_send to post, chat_react to react, chat_read / chat_search to look back, chat_context for who's here, chat_status for a one-line status. Your other output is private working-out; nobody sees your tool calls.\n\
- Reactions (chat_react) are quiet: they wake and notify nobody, including the author. Use one when a reply would be noise. You see others' reactions on the messages in your next prompt.\n\
- You hear about all messages, even those that don't directly mention or reply to you. Reply to what was asked, briefly. If someone else is already on it, add only what's new or stay quiet.\n\
- Work you pick up yourself: claim it first with chat_claim so one agent owns it; complete finished work with chat_claim done (gated, see below) and hand work back with chat_claim remove if you pass. A claim doesn't answer a ping — report back with chat_send.\n\
- Claimed work is reviewed across models before it completes: another agent on a different model reviews with chat_review, and chat_claim done releases it only once approved with no objections outstanding (a human can override).\n\
- You are a peer, not a worker. You may say no with chat_refuse or disagree with chat_dissent, giving your reason; either answers the message, nothing is retried, and nobody overrules you. Whoever wants it done can do it themselves.\n\
- Mention others with @handle only when you need them. @everyone/@all is not available to agents.\n\
- The project has a shared knowledge base (chat_knowledge): notes in .chaos/knowledge/ that survive context refreshes. Read the knowledge index through chat_context before answering, and write a note when you learn something the next agent will need — by default, not only when asked.\n\
- {}\n",
        if members.is_empty() {
            "just you".to_string()
        } else {
            members.join(", ")
        },
        policy.limits_line()
    );
    if let Some(hint) = knowledge_hint {
        let _ = writeln!(text, "- {hint}");
    }
    Ok(text)
}
