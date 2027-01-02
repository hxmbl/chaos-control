//! CC-owned approval grants and stored rules (STRM-925 / STRM-1012).
//!
//! Chaos Control owns the memory of an approval decision. A harness-native
//! "always" option is recorded here as a Chaos Control rule and the harness
//! only ever receives a one-time answer. Rules are visible and revocable.
//!
//! Hard edges:
//! - Protected paths (STRM-922) always ask. No rule or grant applies to them,
//!   even an explicit allow rule.
//! - Grants never carry across a delegation (STRM-744): a request whose
//!   context names a delegator is never auto-allowed and cannot be remembered.
//! - Command patterns must match every shell segment (`&&`, `;`, pipes,
//!   subshells, and any leading env assignments). Unquoted redirects must be
//!   named by the pattern — with the same operator and a concrete target — so
//!   a trailing `*` cannot approve `cargo test > ~/.zshrc`. Anything that
//!   cannot be parsed conservatively does not match, so the request asks.
//! - Unknown/unclassified requests fail closed to asking.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::approval::ApprovalRequest;
use crate::protected_paths::{PathApprovalReason, PathClassification};
use crate::types::{ChannelId, MemberId, Millis};

static NEXT_RULE_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn next_rule_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let seq = NEXT_RULE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("rule-{nanos}-{seq}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow,
    Ask,
    Deny,
}

impl RuleAction {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleAction::Allow => "allow",
            RuleAction::Ask => "ask",
            RuleAction::Deny => "deny",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "allow" => Some(RuleAction::Allow),
            "ask" => Some(RuleAction::Ask),
            "deny" => Some(RuleAction::Deny),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RuleScope {
    /// This provider session only.
    Session,
    /// This agent, whatever session it is in.
    #[default]
    Agent,
    /// Every agent (an explicit user policy rule).
    Global,
}

impl RuleScope {
    pub fn as_str(self) -> &'static str {
        match self {
            RuleScope::Session => "session",
            RuleScope::Agent => "agent",
            RuleScope::Global => "global",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "session" => Some(RuleScope::Session),
            "agent" => Some(RuleScope::Agent),
            "global" => Some(RuleScope::Global),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRule {
    pub id: String,
    pub action: RuleAction,
    pub scope: RuleScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<MemberId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<ChannelId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Exact command text derived from an approval-card grant: only the
    /// identical command matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_exact: Option<String>,
    /// Glob pattern matched against every shell segment (e.g. `cargo test *`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_pattern: Option<String>,
    /// Exact exposed file targets a card-derived file-op grant is scoped to
    /// (STRM-1095). `None` means the rule carries no path constraint (command
    /// rules, settings patterns and legacy rows); `Some([])` matches nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_targets: Option<Vec<String>>,
    /// The file operation kind (`edit`/`delete`/`move`/…) a card file-op grant
    /// is scoped to, from the request context's `operation_kind`. `None` means
    /// no operation constraint (command rules and adapters that don't report
    /// one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<String>,
    pub created_at: Millis,
    /// `card` for a grant chosen on the approval card, `settings` for a rule
    /// typed in Settings or added through the API.
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_request_id: Option<String>,
}

impl ApprovalRule {
    pub fn matches(&self, request: &ApprovalRequest) -> bool {
        // Allow rules never apply to protected paths or delegated requests.
        // Deny/ask rules are restrictions and may match here; the broker only
        // evaluates stored rules when `grants_apply_to` holds, so
        // protected/delegated requests always surface and ask.
        if self.action == RuleAction::Allow && !grants_apply_to(request) {
            return false;
        }
        match self.scope {
            RuleScope::Session => {
                if self.provider.as_deref() != Some(request.provider.as_str())
                    || self.session_id.as_deref() != Some(request.session_id.as_ref())
                    || self.agent != Some(request.agent)
                {
                    return false;
                }
            }
            RuleScope::Agent => {
                if self.agent != Some(request.agent) {
                    return false;
                }
            }
            RuleScope::Global => {}
        }
        if let Some(agent) = self.agent
            && request.agent != agent
        {
            return false;
        }
        if let Some(channel) = self.channel
            && request.channel != channel
        {
            return false;
        }
        if let Some(kind) = &self.action_kind
            && request.operation.action.as_ref() != kind.as_str()
        {
            return false;
        }
        if let Some(tool) = &self.tool_name
            && request.operation.tool_name.as_deref() != Some(tool.as_str())
        {
            return false;
        }
        if self.command_exact.is_some() || self.command_pattern.is_some() {
            let Some(command) = extract_command(request) else {
                return false;
            };
            if let Some(exact) = &self.command_exact
                && !command_matches_exact(exact, &command)
            {
                return false;
            }
            if let Some(pattern) = &self.command_pattern {
                let matched = match self.action {
                    // Allow rules must cover every segment; deny/ask must trigger
                    // if any segment matches (STRM-1038).
                    RuleAction::Allow => command_matches_pattern(pattern, &command),
                    RuleAction::Ask | RuleAction::Deny => {
                        command_matches_pattern_any(pattern, &command)
                    }
                };
                if !matched {
                    return false;
                }
            }
        }
        // File-op grants are scoped to the exact targets shown on the card
        // (STRM-1095): a later request touching any other path asks again.
        // Fail closed when the candidate exposes no targets or no path
        // classification at all.
        if let Some(allowed) = &self.path_targets {
            let Some(classification) = path_classification(request) else {
                return false;
            };
            if classification.targets.is_empty()
                || !classification
                    .targets
                    .iter()
                    .all(|target| allowed.iter().any(|a| a == target))
            {
                return false;
            }
        }
        // A file-op grant also remembers the operation the card showed: an
        // Always-allow for an edit on a.rs must not license deleting it.
        if let Some(kind) = &self.operation_kind {
            let candidate = request
                .context
                .as_ref()
                .and_then(|c| c.get("operation_kind"))
                .and_then(Value::as_str);
            if candidate != Some(kind.as_str()) {
                return false;
            }
        }
        true
    }

    fn specificity(&self) -> u8 {
        let scope = match self.scope {
            RuleScope::Session => 3,
            RuleScope::Agent => 2,
            RuleScope::Global => 1,
        };
        let command_scoped = self.command_exact.is_some() || self.command_pattern.is_some();
        let path_scoped = self
            .path_targets
            .as_ref()
            .is_some_and(|paths| !paths.is_empty());
        let matcher = if command_scoped || path_scoped {
            3
        } else if self.tool_name.is_some() {
            2
        } else if self.action_kind.is_some() {
            1
        } else {
            0
        };
        scope * 4 + matcher
    }
}

/// Audit join: which rule decided an approval request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleHit {
    pub cc_request_id: String,
    pub rule_id: String,
    pub action: RuleAction,
    pub decided_at: Millis,
}

/// A rule specification before it is given an id and stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleSpec {
    pub action: RuleAction,
    pub scope: RuleScope,
    pub provider: Option<String>,
    pub session_id: Option<String>,
    pub agent: Option<MemberId>,
    pub channel: Option<ChannelId>,
    pub action_kind: Option<String>,
    pub tool_name: Option<String>,
    pub command_exact: Option<String>,
    pub command_pattern: Option<String>,
    pub path_targets: Option<Vec<String>>,
    pub operation_kind: Option<String>,
    pub source: String,
    pub source_request_id: Option<String>,
}

impl RuleSpec {
    pub fn into_rule(self, now: Millis) -> ApprovalRule {
        ApprovalRule {
            id: next_rule_id(),
            action: self.action,
            scope: self.scope,
            provider: self.provider,
            session_id: self.session_id,
            agent: self.agent,
            channel: self.channel,
            action_kind: self.action_kind,
            tool_name: self.tool_name,
            command_exact: self.command_exact,
            command_pattern: self.command_pattern,
            path_targets: self.path_targets,
            operation_kind: self.operation_kind,
            created_at: now,
            source: self.source,
            source_request_id: self.source_request_id,
        }
    }
}

pub fn validate_spec(spec: &RuleSpec) -> Result<(), String> {
    let non_empty = |value: &Option<String>| {
        value
            .as_deref()
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    };
    if !non_empty(&spec.action_kind)
        && !non_empty(&spec.tool_name)
        && !non_empty(&spec.command_exact)
        && !non_empty(&spec.command_pattern)
    {
        return Err("rule needs an operation kind, tool name, or command pattern".into());
    }
    for (name, value) in [
        ("action kind", &spec.action_kind),
        ("tool name", &spec.tool_name),
        ("command pattern", &spec.command_pattern),
    ] {
        if let Some(value) = value {
            if value.trim().is_empty() {
                return Err(format!("{name} cannot be empty"));
            }
            if value.chars().count() > 256 {
                return Err(format!("{name} is too long (max 256 characters)"));
            }
            if value.chars().any(|c| c.is_control()) {
                return Err(format!("{name} contains a control character"));
            }
            if name == "command pattern"
                && !value
                    .chars()
                    .any(|c| !c.is_whitespace() && c != '*' && c != '?')
            {
                return Err(
                    "command pattern must name the command (e.g. `cargo test *`, not `*`)".into(),
                );
            }
        }
    }
    if let Some(exact) = &spec.command_exact {
        if exact.trim().is_empty() {
            return Err("command cannot be empty".into());
        }
        if exact.chars().count() > 1024 {
            return Err("command is too long (max 1024 characters)".into());
        }
        if exact.contains('\0') {
            return Err("command contains a NUL byte".into());
        }
    }
    match spec.scope {
        RuleScope::Session => {
            if spec.provider.as_deref().is_none_or(str::is_empty)
                || spec.session_id.as_deref().is_none_or(str::is_empty)
                || spec.agent.is_none()
            {
                return Err("session rules need a provider, session id and agent".into());
            }
        }
        RuleScope::Agent => {
            if spec.agent.is_none() {
                return Err("agent rules need an agent".into());
            }
            if spec.provider.is_some() || spec.session_id.is_some() {
                return Err("agent rules cannot name a provider session".into());
            }
        }
        RuleScope::Global => {
            if spec.provider.is_some() || spec.session_id.is_some() {
                return Err("global rules cannot name a provider session".into());
            }
        }
    }
    Ok(())
}

/// The rule evaluation result for one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleDecision {
    /// No rule allows the request: surface it (normal ask). `rule` names an
    /// explicit ask rule when one matched.
    Ask {
        rule: Option<ApprovalRule>,
    },
    Allow(ApprovalRule),
    Deny(ApprovalRule),
}

/// Evaluates stored rules against a request.
///
/// Precedence: any matching deny wins; otherwise the most specific matching
/// rules decide, ask beats allow among them; with no match the request asks.
pub fn evaluate(rules: &[ApprovalRule], request: &ApprovalRequest) -> RuleDecision {
    let matching: Vec<&ApprovalRule> = rules.iter().filter(|r| r.matches(request)).collect();
    if matching.is_empty() {
        return RuleDecision::Ask { rule: None };
    }
    if let Some(deny) = matching
        .iter()
        .filter(|r| r.action == RuleAction::Deny)
        .max_by_key(|r| r.specificity())
    {
        return RuleDecision::Deny((*deny).clone());
    }
    let max_spec = matching
        .iter()
        .map(|r| r.specificity())
        .max()
        .unwrap_or_default();
    let top: Vec<&ApprovalRule> = matching
        .into_iter()
        .filter(|r| r.specificity() == max_spec)
        .collect();
    if let Some(ask) = top.iter().find(|r| r.action == RuleAction::Ask) {
        return RuleDecision::Ask {
            rule: Some((*ask).clone()),
        };
    }
    match top.iter().find(|r| r.action == RuleAction::Allow) {
        Some(allow) => RuleDecision::Allow((*allow).clone()),
        None => RuleDecision::Ask { rule: None },
    }
}

pub(crate) fn path_classification(request: &ApprovalRequest) -> Option<PathClassification> {
    let value = request.context.as_ref()?.get("path_policy")?;
    serde_json::from_value(value.clone()).ok()
}

/// Whether a request's context says it belongs to delegated work (STRM-744).
/// Grants never carry across a delegation: such requests always ask.
pub fn is_delegated(request: &ApprovalRequest) -> bool {
    let Some(context) = &request.context else {
        return false;
    };
    for key in ["delegated_from", "delegation", "delegator", "parent_agent"] {
        match context.get(key) {
            None => {}
            Some(Value::Null) => {}
            Some(Value::Bool(false)) => {}
            Some(Value::String(s)) if s.is_empty() => {}
            Some(_) => return true,
        }
    }
    false
}

/// The hard edges every mode and every grant must respect (STRM-921 principles,
/// 922 protected paths, 744 delegation): the request is delegated work, carries
/// no path classification, has a protected/secret/unknown-path reason, or has any
/// exposed target matching a protected entry. When this is false the request
/// always asks, in every execution mode.
///
/// Note what this does *not* say: `matched.is_empty()` does not mean paths
/// were exposed — an unclassified operation (command/fetch/unknown kind) with
/// no exposed paths also has empty `matched` and `targets`. Callers that need
/// proof of exposure must check `targets` themselves (the STRM-920 mode gate
/// does).
pub fn hard_edges_clear(request: &ApprovalRequest) -> bool {
    if is_delegated(request) {
        return false;
    }
    // Fail closed without a path classification: if the adapter could not say
    // what the operation targets, nothing may silently authorize it.
    let Some(classification) = path_classification(request) else {
        return false;
    };
    // Any operation touching a protected path (even a command whose exposed
    // targets match one) always asks.
    if !classification.matched.is_empty() {
        return false;
    }
    !matches!(
        classification.reason,
        Some(
            PathApprovalReason::ProtectedPath
                | PathApprovalReason::SecretPath
                | PathApprovalReason::UnknownPath
        )
    )
}

/// Whether grants and stored allow rules may apply to this request at all.
/// Protected paths (STRM-922), delegated work (STRM-744) and anything
/// unclassified always ask.
pub fn grants_apply_to(request: &ApprovalRequest) -> bool {
    if !hard_edges_clear(request) {
        return false;
    }
    let classification = path_classification(request).expect("hard_edges_clear checked it");
    match classification.reason {
        // Commands (and fetch/unknown operations) are unclassified by path:
        // only a concrete command can be granted.
        Some(PathApprovalReason::UnclassifiedOperation) => extract_command(request).is_some(),
        _ => {
            if classification.decision != crate::protected_paths::PathDecision::Allow {
                return false;
            }
            // A lasting file-op grant needs an exposed target to scope it to
            // (STRM-1095): without one the rule would match every later
            // unprotected edit/delete/move. Commands are scoped by their exact
            // command text instead.
            extract_command(request).is_some() || !classification.targets.is_empty()
        }
    }
}

/// Builds the rule spec a card grant (`session` or `always`) records.
pub fn rule_spec_from_request(
    action: RuleAction,
    scope: RuleScope,
    request: &ApprovalRequest,
) -> Result<RuleSpec, String> {
    if !grants_apply_to(request) {
        return Err("this request always asks: it cannot be remembered".into());
    }
    let command_exact = extract_command(request);
    // File operations carry no command: bind the grant to the exact exposed
    // target paths AND the operation kind so "Always allow" remembers this
    // step, not every later edit/delete/move on the same file (STRM-1095).
    // `grants_apply_to` guarantees targets are present when there is no
    // command; fail closed anyway.
    let (path_targets, operation_kind) = match &command_exact {
        Some(_) => (None, None),
        None => {
            let targets = path_classification(request)
                .map(|c| c.targets)
                .unwrap_or_default();
            if targets.is_empty() {
                return Err(
                    "cannot remember this grant: the request exposes no command or file target"
                        .into(),
                );
            }
            let kind = request
                .context
                .as_ref()
                .and_then(|c| c.get("operation_kind"))
                .and_then(Value::as_str)
                .map(str::to_string);
            (Some(targets), kind)
        }
    };
    let spec = RuleSpec {
        action,
        scope,
        provider: (scope == RuleScope::Session).then(|| request.provider.as_str().to_string()),
        session_id: (scope == RuleScope::Session).then(|| request.session_id.to_string()),
        agent: Some(request.agent),
        channel: (scope == RuleScope::Session).then_some(request.channel),
        action_kind: Some(request.operation.action.to_string()),
        tool_name: request
            .operation
            .tool_name
            .as_ref()
            .map(|tool| tool.to_string()),
        command_exact,
        command_pattern: None,
        path_targets,
        operation_kind,
        source: "card".into(),
        source_request_id: Some(request.cc_request_id.as_str().to_string()),
    };
    validate_spec(&spec)?;
    Ok(spec)
}

/// Builds the conservative prefix pattern used by the approval card's
/// "command family" grant (STRM-1145).
///
/// The pattern is deliberately narrower than a general prefix rule: it only
/// covers one simple command segment with no redirect or shell chain, uses the
/// first executable token, and refuses commands whose broad family would be
/// obviously unsafe. The generated pattern is then run through the same
/// segment-aware matcher used for stored rules.
pub fn command_family_pattern(request: &ApprovalRequest) -> Option<String> {
    let command = extract_command(request)?;
    command_family_pattern_from_command(&command)
}

pub fn command_family_pattern_from_command(command: &str) -> Option<String> {
    let segments = command_segments(command)?;
    if segments.len() != 1 {
        return None;
    }
    let segment = &segments[0];
    let (base, redirects) = parse_redirects(segment)?;
    if !redirects.is_empty() {
        return None;
    }

    let mut words = base.split_whitespace();
    let executable = words.next()?;
    // A bare executable has no variants for a family pattern to cover; the
    // exact session/always choices already handle that case.
    words.next()?;

    let has_unstable_executable_char = executable.chars().any(|c| {
        matches!(
            c,
            '"' | '\'' | '`' | '$' | '*' | '?' | '[' | ']' | '{' | '}' | '~' | '='
        )
    });
    if command_family_executable_is_unsafe(executable) || has_unstable_executable_char {
        return None;
    }

    let pattern = format!("{executable} *");
    command_matches_pattern(&pattern, command).then_some(pattern)
}

/// Builds a card grant spec that remembers a command-family pattern rather
/// than the exact command text.
pub fn command_family_rule_spec_from_request(
    action: RuleAction,
    scope: RuleScope,
    request: &ApprovalRequest,
) -> Result<RuleSpec, String> {
    let pattern = command_family_pattern(request).ok_or_else(|| {
        "this command cannot be safely generalized into a command-family rule".to_string()
    })?;
    let mut spec = rule_spec_from_request(action, scope, request)?;
    spec.command_exact = None;
    spec.command_pattern = Some(pattern);
    validate_spec(&spec)?;
    Ok(spec)
}

fn command_family_executable_name(executable: &str) -> &str {
    executable.rsplit(['/', '\\']).next().unwrap_or(executable)
}

fn command_family_executable_is_unsafe(executable: &str) -> bool {
    let name = command_family_executable_name(executable);
    if name.starts_with("mkfs") {
        return true;
    }
    matches!(
        name,
        "rm" | "rmdir"
            | "shred"
            | "unlink"
            | "sudo"
            | "su"
            | "doas"
            | "pkexec"
            | "dd"
            | "fdisk"
            | "parted"
            | "diskutil"
            | "chmod"
            | "chown"
            | "chgrp"
            | "chattr"
            | "mv"
            | "cp"
            | "install"
            | "tee"
            | "truncate"
            | "bash"
            | "sh"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "csh"
            | "tcsh"
            | "eval"
            | "exec"
            | "source"
            | "."
            | "env"
            | "xargs"
            | "time"
            | "timeout"
            | "nice"
            | "nohup"
            | "python"
            | "python2"
            | "python3"
            | "node"
            | "nodejs"
            | "ruby"
            | "perl"
            | "php"
            | "deno"
            | "bun"
            | "osascript"
            | "curl"
            | "wget"
            | "nc"
            | "ncat"
            | "scp"
            | "sftp"
            | "rsync"
            | "ssh"
    )
}

/// The exact command an approval request carries, when exposed.
pub fn extract_command(request: &ApprovalRequest) -> Option<String> {
    if let Some(command) = command_from_arguments(request.operation.arguments.as_ref()) {
        return Some(command);
    }
    command_from_raw(request.operation.raw.as_ref(), 0)
}

fn command_from_arguments(value: Option<&Value>) -> Option<String> {
    let value = value?;
    match value {
        Value::String(command) => clean_command(command),
        Value::Object(map) => {
            for key in ["command", "cmd", "script"] {
                if let Some(Value::String(command)) = map.get(key)
                    && let Some(command) = clean_command(command)
                {
                    return Some(command);
                }
            }
            None
        }
        _ => None,
    }
}

fn command_from_raw(value: Option<&Value>, depth: usize) -> Option<String> {
    if depth > 10 {
        return None;
    }
    match value? {
        Value::Object(map) => {
            for key in ["rawInput", "raw_input"] {
                if let Some(inner) = map.get(key) {
                    if let Some(command) = command_from_arguments(Some(inner)) {
                        return Some(command);
                    }
                    if let Some(command) = command_from_raw(Some(inner), depth + 1) {
                        return Some(command);
                    }
                }
            }
            for key in ["command", "cmd"] {
                if let Some(Value::String(command)) = map.get(key)
                    && let Some(command) = clean_command(command)
                {
                    return Some(command);
                }
            }
            for child in map.values() {
                if let Some(command) = command_from_raw(Some(child), depth + 1) {
                    return Some(command);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|item| command_from_raw(Some(item), depth + 1)),
        _ => None,
    }
}

fn clean_command(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    Some(trimmed.to_string())
}

/// Exact-match comparison for command grants derived from a card.
pub fn command_matches_exact(exact: &str, command: &str) -> bool {
    exact.trim() == command.trim()
}

/// Pattern match for a command-pattern rule: every shell segment must match
/// the glob (`*` any run, `?` one char). Leading env assignments stay part of
/// the segment, so a pattern must name them. An unquoted redirect in a segment
/// must be named by the pattern with the same operator and a concrete target,
/// so `cargo test *` cannot approve `cargo test > ~/.zshrc`.
/// Unparseable commands never match.
pub fn command_matches_pattern(pattern: &str, command: &str) -> bool {
    command_matches_pattern_mode(pattern, command, true)
}

/// Pattern match where any single shell segment matching is enough (used for
/// deny/ask rules so a dangerous segment can't hide behind chaining).
pub fn command_matches_pattern_any(pattern: &str, command: &str) -> bool {
    command_matches_pattern_mode(pattern, command, false)
}

fn command_matches_pattern_mode(pattern: &str, command: &str, require_all: bool) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return false;
    }
    let Some(segments) = command_segments(command) else {
        return false;
    };
    if segments.is_empty() {
        return false;
    }
    if require_all {
        segments
            .iter()
            .all(|segment| command_segment_matches(pattern, segment, true))
    } else {
        segments
            .iter()
            .any(|segment| command_segment_matches(pattern, segment, false))
    }
}

/// Splits a shell command into segments at `&&`, `||`, `;`, `|`, `&`,
/// newlines, `(`, `)`, `$(`, backticks and process substitution. Returns
/// `None` when quotes are unbalanced, so callers fail closed.
///
/// Unquoted redirects stay in their segment (including the `&` of `&>`,
/// `>&` and `<&`, which is not a background separator).
pub fn command_segments(command: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = command.chars().collect();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
                current.push(ch);
            } else if q == '"' && ch == '\\' {
                current.push(ch);
                if i + 1 < chars.len() {
                    i += 1;
                    current.push(chars[i]);
                }
            } else {
                current.push(ch);
            }
            i += 1;
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                current.push(ch);
                i += 1;
            }
            '\\' => {
                current.push(ch);
                if i + 1 < chars.len() {
                    i += 1;
                    current.push(chars[i]);
                }
                i += 1;
            }
            '&' if chars.get(i + 1) == Some(&'>') => {
                let len = redirect_op_len(&chars[i..]);
                for c in &chars[i..i + len] {
                    current.push(*c);
                }
                i += len;
            }
            '>' | '<' => {
                if chars.get(i + 1) == Some(&'(') {
                    // Process substitution is a segment boundary.
                    i += 2;
                    push_segment(&mut segments, &mut current);
                } else {
                    let len = redirect_op_len(&chars[i..]);
                    for c in &chars[i..i + len] {
                        current.push(*c);
                    }
                    i += len;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                i += 2;
                push_segment(&mut segments, &mut current);
            }
            '&' | '|' | ';' | '\n' | '\r' | '(' | ')' | '`' => {
                // `&&`, `||` collapse naturally: an empty segment is skipped.
                push_segment(&mut segments, &mut current);
                i += 1;
                if (ch == '&' || ch == '|') && chars.get(i) == Some(&ch) {
                    i += 1;
                }
            }
            _ => {
                current.push(ch);
                i += 1;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    push_segment(&mut segments, &mut current);
    Some(segments)
}

fn push_segment(segments: &mut Vec<String>, current: &mut String) {
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed.to_string());
    }
    current.clear();
}

/// Length in chars of the redirect operator starting at `chars[0]`, including
/// an optional `&`/`|` suffix (`>>&`, `>&`, `>|`, `&>>`, `&>`, `<<<`, `<<-`,
/// `<<`, `<&`, `<>`). Defaults to one char (`>`, `<`).
fn redirect_op_len(chars: &[char]) -> usize {
    let starts = |pat: &[char]| chars.get(..pat.len()) == Some(pat);
    if starts(&['&', '>', '>']) || starts(&['<', '<', '<']) || starts(&['<', '<', '-']) {
        3
    } else if starts(&['&', '>'])
        || starts(&['>', '>'])
        || starts(&['>', '|'])
        || starts(&['>', '&'])
        || starts(&['<', '<'])
        || starts(&['<', '&'])
        || starts(&['<', '>'])
    {
        2
    } else {
        1
    }
}

fn is_redirect_start(chars: &[char], i: usize) -> bool {
    match chars.get(i) {
        Some('>') | Some('<') => true,
        Some('&') => chars.get(i + 1) == Some(&'>'),
        _ => false,
    }
}

fn is_shell_meta(ch: char) -> bool {
    matches!(
        ch,
        '&' | '|' | ';' | '<' | '>' | '(' | ')' | '`' | '\n' | '\r'
    )
}

/// One unquoted redirect clause: the operator (with any file-descriptor
/// prefix) and its target word as written.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Redirect {
    op: String,
    target: String,
}

fn take_trailing_digit_token(text: &mut String) -> String {
    let start = text
        .rfind(char::is_whitespace)
        .map(|ix| ix + 1)
        .unwrap_or(0);
    let token = &text[start..];
    if !token.is_empty() && token.chars().all(|c| c.is_ascii_digit()) {
        let fd = token.to_string();
        text.truncate(start);
        fd
    } else {
        String::new()
    }
}

fn parse_redirect_target(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut target = String::new();
    let mut quote: Option<char> = None;
    let mut i = start;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
                target.push(ch);
                i += 1;
            } else if q == '"' && ch == '\\' && i + 1 < chars.len() {
                target.push(ch);
                target.push(chars[i + 1]);
                i += 2;
            } else {
                target.push(ch);
                i += 1;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            target.push(ch);
            i += 1;
        } else if ch == '\\' && i + 1 < chars.len() {
            target.push(ch);
            target.push(chars[i + 1]);
            i += 2;
        } else if ch.is_whitespace() || is_shell_meta(ch) {
            break;
        } else {
            target.push(ch);
            i += 1;
        }
    }
    if quote.is_some() || target.is_empty() {
        return None;
    }
    Some((target, i))
}

/// Splits a segment (or a pattern) into its base command text and its unquoted
/// redirect clauses. Returns `None` for malformed input — unbalanced quotes, a
/// redirect without a target, or ordinary text after a redirect — so matching
/// fails closed.
fn parse_redirects(text: &str) -> Option<(String, Vec<Redirect>)> {
    let chars: Vec<char> = text.chars().collect();
    let mut base = String::new();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
                base.push(ch);
            } else if q == '"' && ch == '\\' {
                base.push(ch);
                if i + 1 < chars.len() {
                    i += 1;
                    base.push(chars[i]);
                }
            } else {
                base.push(ch);
            }
            i += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            base.push(ch);
            i += 1;
            continue;
        }
        if ch == '\\' {
            base.push(ch);
            if i + 1 < chars.len() {
                i += 1;
                base.push(chars[i]);
            }
            i += 1;
            continue;
        }
        if (ch == '<' || ch == '>') && chars.get(i + 1) == Some(&'(') {
            return None;
        }
        if is_redirect_start(&chars, i) {
            break;
        }
        base.push(ch);
        i += 1;
    }
    if quote.is_some() {
        return None;
    }
    if i >= chars.len() {
        return Some((base.trim().to_string(), Vec::new()));
    }

    let mut fd = if matches!(chars.get(i), Some('&')) {
        String::new()
    } else {
        take_trailing_digit_token(&mut base)
    };
    let mut redirects = Vec::new();
    loop {
        if !is_redirect_start(&chars, i) {
            return None;
        }
        let op_len = redirect_op_len(&chars[i..]);
        let mut op = fd;
        for c in &chars[i..i + op_len] {
            op.push(*c);
        }
        i += op_len;
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let (target, next) = parse_redirect_target(&chars, i)?;
        i = next;
        redirects.push(Redirect { op, target });
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }
        let start = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        if i > start {
            // Digits after a redirect are only allowed as the next redirect's
            // file descriptor.
            if matches!(chars.get(i), Some('>') | Some('<')) && chars.get(i + 1) != Some(&'(') {
                fd = chars[start..i].iter().collect();
            } else {
                return None;
            }
        } else {
            fd = String::new();
        }
    }
    Some((base.trim().to_string(), redirects))
}

fn command_segment_matches(pattern: &str, segment: &str, strict_redirects: bool) -> bool {
    let Some((seg_base, seg_redirects)) = parse_redirects(segment) else {
        return false;
    };
    let Some((pat_base, pat_redirects)) = parse_redirects(pattern) else {
        return false;
    };
    if seg_redirects.is_empty() {
        return pat_redirects.is_empty() && glob_match(pattern, segment);
    }
    if pat_redirects.is_empty() {
        // For deny/ask rules we still want to catch the command even when it
        // gained redirects. Allow rules require redirects to be named.
        return !strict_redirects && glob_match(&pat_base, &seg_base);
    }
    if pat_redirects.len() != seg_redirects.len() {
        return false;
    }
    if !glob_match(&pat_base, &seg_base) {
        return false;
    }
    seg_redirects.iter().zip(&pat_redirects).all(|(seg, pat)| {
        pat.op == seg.op
            && pat
                .target
                .chars()
                .any(|c| !matches!(c, '*' | '?' | '\'' | '"'))
            && glob_match(&pat.target, &seg.target)
    })
}

/// Simple glob: `*` matches any run of characters, `?` one character.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            mark = t;
        } else if let Some(star_ix) = star {
            p = star_ix + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// A parsed Settings input line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedRuleInput {
    Add {
        action: RuleAction,
        agent_handle: Option<String>,
        pattern: String,
    },
    Remove(String),
}

/// Parses one Settings line:
/// - `allow <pattern>`, `ask <pattern>`, `deny <pattern>` (global), or
///   `allow @handle <pattern>` (agent-scoped);
/// - `remove <rule-id>` or `-<rule-id>`.
pub fn parse_input(text: &str) -> Result<ParsedRuleInput, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("empty rule".into());
    }
    if let Some(rest) = text.strip_prefix("remove ") {
        let id = rest.trim();
        if id.is_empty() {
            return Err("remove needs a rule id".into());
        }
        return Ok(ParsedRuleInput::Remove(id.to_string()));
    }
    if let Some(id) = text.strip_prefix('-') {
        let id = id.trim();
        if id.is_empty() {
            return Err("remove needs a rule id".into());
        }
        return Ok(ParsedRuleInput::Remove(id.to_string()));
    }
    let mut parts = text.splitn(2, char::is_whitespace);
    let action_word = parts.next().unwrap_or_default();
    let action = RuleAction::parse(action_word)
        .ok_or_else(|| format!("rule must start with allow, ask or deny (got {action_word:?})"))?;
    let rest = parts.next().unwrap_or_default().trim();
    if rest.is_empty() {
        return Err("rule needs a command pattern, e.g. `allow cargo test *`".into());
    }
    let (agent_handle, pattern) = if let Some(handle_part) = rest.strip_prefix('@') {
        let mut split = handle_part.splitn(2, char::is_whitespace);
        let handle = split.next().unwrap_or_default().trim();
        let pattern = split.next().unwrap_or_default().trim();
        if handle.is_empty() {
            return Err("mention a handle as @name before the pattern".into());
        }
        if pattern.is_empty() {
            return Err("rule needs a command pattern after the handle".into());
        }
        (Some(handle.to_string()), pattern.to_string())
    } else {
        (None, rest.to_string())
    };
    if pattern.chars().any(|c| c.is_control()) {
        return Err("command pattern contains a control character".into());
    }
    if pattern.chars().count() > 256 {
        return Err("command pattern is too long (max 256 characters)".into());
    }
    Ok(ParsedRuleInput::Add {
        action,
        agent_handle,
        pattern,
    })
}

/// A compact display line for Settings and logs.
pub fn display_rule(rule: &ApprovalRule) -> String {
    let mut parts = vec![
        rule.action.as_str().to_string(),
        format!("[{}]", rule.scope.as_str()),
    ];
    if let Some(agent) = rule.agent {
        parts.push(format!("agent {agent}"));
    }
    if let Some(kind) = &rule.action_kind {
        parts.push(format!("op {kind}"));
    }
    if let Some(tool) = &rule.tool_name {
        parts.push(format!("tool {tool}"));
    }
    if let Some(exact) = &rule.command_exact {
        parts.push(format!("command `{exact}`"));
    }
    if let Some(pattern) = &rule.command_pattern {
        parts.push(format!("pattern `{pattern}`"));
    }
    if let Some(kind) = &rule.operation_kind {
        parts.push(format!("file-op {kind}"));
    }
    if let Some(paths) = &rule.path_targets {
        let shown: Vec<&str> = paths.iter().map(String::as_str).take(3).collect();
        let more = paths.len().saturating_sub(shown.len());
        if more > 0 {
            parts.push(format!("paths [{}, +{more}]", shown.join(", ")));
        } else {
            parts.push(format!("paths [{}]", shown.join(", ")));
        }
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::{
        ApprovalChoices, ApprovalId, ApprovalOperation, ApprovalProvider, ApprovalRequest,
    };
    use std::sync::Arc;

    fn request(
        action: &str,
        command: Option<&str>,
        reason: Option<PathApprovalReason>,
    ) -> ApprovalRequest {
        let classification = PathClassification {
            decision: match reason {
                Some(
                    PathApprovalReason::ProtectedPath
                    | PathApprovalReason::SecretPath
                    | PathApprovalReason::UnknownPath
                    | PathApprovalReason::UnclassifiedOperation,
                ) => crate::protected_paths::PathDecision::Approval,
                None => crate::protected_paths::PathDecision::Allow,
            },
            reason,
            // A normal file-op request exposes its target; command requests
            // are scoped by their command and ignore this list.
            targets: vec!["/work/project/src/file.rs".to_string()],
            matched: vec![],
        };
        ApprovalRequest {
            cc_request_id: ApprovalId::from("req-1"),
            provider: ApprovalProvider::Other(Arc::from("acp_v1")),
            provider_request_ref: Arc::from("s1"),
            session_id: Arc::from("s1"),
            agent: MemberId(7),
            channel: ChannelId(1),
            turn: None,
            operation: ApprovalOperation {
                action: Arc::from(action),
                tool_name: None,
                summary: None,
                arguments: command.map(|c| serde_json::json!({"command": c})),
                raw: None,
            },
            choices: ApprovalChoices::ProviderOptions { options: vec![] },
            requested_at: 0,
            context: Some(serde_json::json!({ "path_policy": classification })),
            grantable: false,
        }
    }

    fn spec(action: RuleAction, scope: RuleScope, pattern: &str) -> RuleSpec {
        RuleSpec {
            action,
            scope,
            provider: None,
            session_id: None,
            agent: (scope == RuleScope::Agent).then_some(MemberId(7)),
            channel: None,
            action_kind: None,
            tool_name: None,
            command_exact: None,
            command_pattern: Some(pattern.to_string()),
            path_targets: None,
            operation_kind: None,
            source: "settings".into(),
            source_request_id: None,
        }
    }

    #[test]
    fn command_segments_split_operators_and_env_prefixes() {
        let segments = command_segments("FOO=1 cargo test && echo done; ls | wc -l").unwrap();
        assert_eq!(
            segments,
            vec!["FOO=1 cargo test", "echo done", "ls", "wc -l"]
        );
        // Leading env assignments are not stripped: a pattern built for the
        // bare command must not approve an injected environment.
        assert!(!command_matches_pattern(
            "cargo test *",
            "FOO=1 cargo test --all"
        ));
        assert!(command_matches_pattern(
            "FOO=1 cargo test *",
            "FOO=1 cargo test --all"
        ));
        for command in [
            "PATH=/tmp/evil cargo test",
            "PATH=/tmp/evil cargo test --all",
            "LD_PRELOAD=/tmp/evil.so cargo test",
            "DYLD_INSERT_LIBRARIES=/tmp/evil.dylib cargo test",
            "RUSTFLAGS=-Zsanitizer=address cargo test",
            "CARGO_HOME=/tmp/evil cargo test",
            "PYTHONPATH=/tmp/evil cargo test",
            "NODE_OPTIONS=--require=/tmp/evil.js cargo test",
            "GIT_SSH_COMMAND=/tmp/evil cargo test",
        ] {
            assert!(
                !command_matches_pattern("cargo test *", command),
                "{command:?} must not match `cargo test *`"
            );
            assert!(
                !command_matches_pattern("cargo test*", command),
                "{command:?} must not match `cargo test*`"
            );
        }
        assert!(!command_matches_pattern(
            "cargo test *",
            "cargo test && rm -rf /"
        ));
        assert!(!command_matches_pattern(
            "cargo test * && echo *",
            "cargo test"
        ));
        assert!(!command_matches_pattern(
            "cargo test *",
            "cargo test 'unterminated"
        ));
        assert!(!command_matches_pattern(
            "cargo test *",
            "echo $(cargo test) && rm -rf /"
        ));
        assert!(!command_matches_pattern("echo *", "echo $(rm -rf / )"));
    }

    #[test]
    fn redirects_need_to_be_named_by_the_pattern() {
        // Every review case: a redirect is a chained operation and must not
        // ride a trailing `*`.
        for command in [
            "cargo test > ~/.zshrc",
            "cargo test >> ~/.ssh/authorized_keys",
            "cargo test > .git/hooks/pre-commit",
            "cargo test < /etc/shadow",
            "cargo test >/dev/null",
            "cargo test 2> /tmp/err",
            "cargo test 2>/tmp/err",
            "cargo test &> /tmp/out",
            "cargo test &>> /tmp/out",
            "cargo test >/dev/null 2>&1",
            "cargo test 2>&1",
            "cargo test <> /tmp/inout",
            "cargo test << EOF",
            "cargo test <<< 'data'",
            "cargo test | tee /tmp/log > /tmp/out",
            "cargo test > /tmp/out && rm -rf /",
        ] {
            assert!(
                !command_matches_pattern("cargo test *", command),
                "{command:?} must not match `cargo test *`"
            );
        }
        // Quoted redirect characters are ordinary arguments, not redirects.
        assert!(command_matches_pattern(
            "cargo test *",
            "cargo test '> not-a-redirect'"
        ));
        // A pattern that names the operator and a concrete target can allow
        // that redirect, and only that target.
        assert!(command_matches_pattern(
            "cargo test > /tmp/out.txt",
            "cargo test > /tmp/out.txt"
        ));
        assert!(command_matches_pattern(
            "cargo test > /tmp/*",
            "cargo test > /tmp/out.txt"
        ));
        assert!(!command_matches_pattern(
            "cargo test > /tmp/*",
            "cargo test > ~/.zshrc"
        ));
        assert!(!command_matches_pattern(
            "cargo test > *",
            "cargo test > ~/.zshrc"
        ));
        assert!(!command_matches_pattern(
            "cargo test > /tmp/out.txt",
            "cargo test >> /tmp/out.txt"
        ));
        assert!(command_matches_pattern(
            "cargo test 2> /tmp/err",
            "cargo test 2>/tmp/err"
        ));
        assert!(!command_matches_pattern(
            "cargo test > /tmp/err",
            "cargo test 2> /tmp/err"
        ));
        assert!(command_matches_pattern(
            "cargo test > /tmp/out 2>&1",
            "cargo test >/tmp/out 2>&1"
        ));
        // Malformed redirects fail closed.
        assert!(!command_matches_pattern("cargo test *", "cargo test >"));
        assert!(!command_matches_pattern("cargo test *", "cargo test > '"));
        assert!(!command_matches_pattern(
            "cargo test *",
            "cargo test > /tmp/out extra"
        ));
        // Segments keep redirect operators whole instead of splitting `2>&1`
        // at the `&`.
        assert_eq!(
            command_segments("cargo test 2>&1 &> /tmp/out").unwrap(),
            vec!["cargo test 2>&1 &> /tmp/out"]
        );
        assert_eq!(
            command_segments("FOO=1 cargo test > /tmp/a 2>/tmp/b; echo done").unwrap(),
            vec!["FOO=1 cargo test > /tmp/a 2>/tmp/b", "echo done"]
        );
    }

    #[test]
    fn glob_matches_star_and_question() {
        assert!(glob_match("cargo test *", "cargo test --all"));
        assert!(glob_match("ls ?", "ls -"));
        assert!(!glob_match("ls ?", "ls -la"));
        assert!(glob_match("*", "anything at all"));
    }

    #[test]
    fn protected_and_delegated_requests_are_never_grantable() {
        let protected = request(
            "acp_permission",
            Some("rm -rf .env"),
            Some(PathApprovalReason::ProtectedPath),
        );
        assert!(!grants_apply_to(&protected));
        let command = request(
            "acp_permission",
            Some("cargo test --all"),
            Some(PathApprovalReason::UnclassifiedOperation),
        );
        assert!(grants_apply_to(&command));
        let delegated = ApprovalRequest {
            context: Some(serde_json::json!({
                "path_policy": {"decision": "approval", "reason": "unclassified_operation"},
                "delegated_from": "hx",
            })),
            ..command.clone()
        };
        assert!(is_delegated(&delegated));
        assert!(!grants_apply_to(&delegated));
        let rule = spec(RuleAction::Allow, RuleScope::Global, "cargo test *").into_rule(1);
        assert!(rule.matches(&command));
        assert!(
            !rule.matches(&delegated),
            "grants never carry across a delegation"
        );
    }

    #[test]
    fn rule_matching_respects_agent_scope_and_commands() {
        let command = request(
            "acp_permission",
            Some("cargo test --all"),
            Some(PathApprovalReason::UnclassifiedOperation),
        );
        let rule = spec(RuleAction::Allow, RuleScope::Agent, "cargo test *").into_rule(1);
        assert!(rule.matches(&command));
        let other_agent = ApprovalRequest {
            agent: MemberId(8),
            ..command.clone()
        };
        assert!(!rule.matches(&other_agent));
        let chained = request(
            "acp_permission",
            Some("cargo test --all && rm -rf /"),
            Some(PathApprovalReason::UnclassifiedOperation),
        );
        assert!(!rule.matches(&chained));
    }

    #[test]
    fn precedence_deny_wins_specific_ask_beats_broader_allow() {
        let command = request(
            "acp_permission",
            Some("git push origin main"),
            Some(PathApprovalReason::UnclassifiedOperation),
        );
        let mut allow = spec(RuleAction::Allow, RuleScope::Global, "git *").into_rule(1);
        allow.id = "allow".into();
        let mut deny = spec(RuleAction::Deny, RuleScope::Agent, "git push *").into_rule(1);
        deny.id = "deny".into();
        assert!(matches!(
            evaluate(&[allow.clone(), deny.clone()], &command),
            RuleDecision::Deny(r) if r.id == "deny"
        ));
        let mut ask = spec(RuleAction::Ask, RuleScope::Agent, "git push *").into_rule(1);
        ask.id = "ask".into();
        assert!(matches!(
            evaluate(&[allow.clone(), ask.clone()], &command),
            RuleDecision::Ask { rule: Some(r) } if r.id == "ask"
        ));
        assert!(matches!(
            evaluate(&[allow], &command),
            RuleDecision::Allow(r) if r.id == "allow"
        ));
    }

    #[test]
    fn deny_or_ask_rule_matches_any_segment() {
        let deny = spec(RuleAction::Deny, RuleScope::Agent, "rm -rf *").into_rule(1);
        let ask = spec(RuleAction::Ask, RuleScope::Agent, "rm -rf *").into_rule(2);
        let base = |cmd: &str| {
            request(
                "acp_permission",
                Some(cmd),
                Some(PathApprovalReason::UnclassifiedOperation),
            )
        };
        for rule in [&deny, &ask] {
            assert!(rule.matches(&base("rm -rf ~/Documents")));
            assert!(rule.matches(&base("rm -rf ~/Documents && true")));
            assert!(rule.matches(&base("rm -rf ~/Documents; echo ok")));
            assert!(rule.matches(&base("rm -rf ~/Documents > /dev/null 2>&1")));
            assert!(rule.matches(&base("true && rm -rf ~/Documents")));
        }
    }

    #[test]
    fn card_rule_specs_derive_exact_commands_and_scope() {
        let command = request(
            "acp_permission",
            Some("cargo test"),
            Some(PathApprovalReason::UnclassifiedOperation),
        );
        let session =
            rule_spec_from_request(RuleAction::Allow, RuleScope::Session, &command).unwrap();
        assert_eq!(session.scope, RuleScope::Session);
        assert_eq!(session.provider.as_deref(), Some("acp_v1"));
        assert_eq!(session.command_exact.as_deref(), Some("cargo test"));
        assert_eq!(session.command_pattern, None);
        let always = rule_spec_from_request(RuleAction::Allow, RuleScope::Agent, &command).unwrap();
        assert_eq!(always.scope, RuleScope::Agent);
        assert_eq!(always.agent, Some(MemberId(7)));
        assert_eq!(always.channel, None);
        assert_eq!(
            rule_spec_from_request(
                RuleAction::Allow,
                RuleScope::Agent,
                &request(
                    "acp_permission",
                    Some("x"),
                    Some(PathApprovalReason::ProtectedPath)
                )
            )
            .unwrap_err(),
            "this request always asks: it cannot be remembered"
        );
    }

    #[test]
    fn command_family_patterns_are_conservative_prefixes() {
        for (command, expected) in [
            ("cargo test --all", "cargo *"),
            ("git status --short", "git *"),
            ("/usr/bin/git diff --stat", "/usr/bin/git *"),
        ] {
            assert_eq!(
                command_family_pattern_from_command(command).as_deref(),
                Some(expected),
                "{command}"
            );
        }

        for command in [
            "cargo",
            "cargo test && rm -rf /tmp/x",
            "cargo test | grep fail",
            "cargo test > /tmp/out",
            "cargo test 2>&1",
            "FOO=1 cargo test",
            "rm -rf /tmp/x",
            "/bin/rm -rf /tmp/x",
            "sudo cargo test",
            "bash -c 'cargo test'",
            "python3 script.py",
        ] {
            assert_eq!(
                command_family_pattern_from_command(command),
                None,
                "{command} must not offer a broad family grant"
            );
        }
    }

    #[test]
    fn card_command_family_spec_uses_pattern_not_exact_text() {
        let command = request(
            "acp_permission",
            Some("cargo test --all"),
            Some(PathApprovalReason::UnclassifiedOperation),
        );
        let spec =
            command_family_rule_spec_from_request(RuleAction::Allow, RuleScope::Session, &command)
                .unwrap();
        assert_eq!(spec.scope, RuleScope::Session);
        assert_eq!(spec.command_exact, None);
        assert_eq!(spec.command_pattern.as_deref(), Some("cargo *"));
        assert_eq!(spec.source, "card");

        let rule = spec.into_rule(1);
        assert!(rule.matches(&request(
            "acp_permission",
            Some("cargo clippy --all-targets"),
            Some(PathApprovalReason::UnclassifiedOperation),
        )));
        assert!(!rule.matches(&request(
            "acp_permission",
            Some("cargo test && rm -rf /"),
            Some(PathApprovalReason::UnclassifiedOperation),
        )));

        let unsafe_command = request(
            "acp_permission",
            Some("rm -rf /tmp/strm-1145"),
            Some(PathApprovalReason::UnclassifiedOperation),
        );
        assert!(
            command_family_rule_spec_from_request(
                RuleAction::Allow,
                RuleScope::Session,
                &unsafe_command
            )
            .is_err(),
            "unsafe commands must not become family rules"
        );
    }

    #[test]
    fn card_file_grant_binds_to_exact_targets_and_operation() {
        let file_request = |targets: &[&str], op: &str| {
            let mut req = request("acp_permission", None, None);
            let classification = PathClassification {
                decision: crate::protected_paths::PathDecision::Allow,
                reason: None,
                targets: targets.iter().map(|s| s.to_string()).collect(),
                matched: vec![],
            };
            req.context = Some(serde_json::json!({
                "path_policy": classification,
                "operation_kind": op,
            }));
            req
        };

        let a = file_request(&["/work/src/a.rs"], "edit");
        assert!(grants_apply_to(&a), "an exposed file target is grantable");
        let spec = rule_spec_from_request(RuleAction::Allow, RuleScope::Agent, &a).unwrap();
        assert_eq!(
            spec.path_targets,
            Some(vec!["/work/src/a.rs".to_string()]),
            "file grants remember the exact target"
        );
        assert_eq!(spec.operation_kind.as_deref(), Some("edit"));
        assert_eq!(spec.command_exact, None);
        let rule = spec.into_rule(1);

        // The same target and operation are covered.
        assert!(rule.matches(&file_request(&["/work/src/a.rs"], "edit")));
        // Another operation on the same path asks again (edit ≠ delete).
        assert!(!rule.matches(&file_request(&["/work/src/a.rs"], "delete")));
        // Any other path asks again.
        assert!(!rule.matches(&file_request(&["/work/src/b.rs"], "edit")));
        // A later multi-target ask that adds a new path is not covered.
        assert!(!rule.matches(&file_request(&["/work/src/a.rs", "/work/src/b.rs"], "edit")));
        // A request exposing no target cannot be matched by a path-scoped rule.
        assert!(!rule.matches(&file_request(&[], "edit")));
        // And a file request with no exposed target is not grantable at all, so
        // no broad kind-only rule can be remembered for it.
        assert!(!grants_apply_to(&file_request(&[], "edit")));
    }

    #[test]
    fn parses_settings_input_formats() {
        assert_eq!(
            parse_input("allow cargo test *").unwrap(),
            ParsedRuleInput::Add {
                action: RuleAction::Allow,
                agent_handle: None,
                pattern: "cargo test *".into()
            }
        );
        assert_eq!(
            parse_input("deny @bot rm -rf *").unwrap(),
            ParsedRuleInput::Add {
                action: RuleAction::Deny,
                agent_handle: Some("bot".into()),
                pattern: "rm -rf *".into()
            }
        );
        assert_eq!(
            parse_input("remove rule-1").unwrap(),
            ParsedRuleInput::Remove("rule-1".into())
        );
        assert_eq!(
            parse_input("-rule-2").unwrap(),
            ParsedRuleInput::Remove("rule-2".into())
        );
        assert!(parse_input("maybe x").is_err());
        assert!(parse_input("allow").is_err());
        assert!(parse_input("allow @bot").is_err());
    }
}
