//! Chaos Control-owned approval requests for mediated agent operations (STRM-612).
//!
//! This module defines the contract between an adapter/provider integration and
//! Chaos Control's approval authority. Adapters must not auto-approve requests
//! that require user approval, must not synthesize provider option/decision
//! semantics, and must treat timeout/disconnect/loss/ambiguity as fail-closed
//! (never approval, never replay).
//!
//! Consumers are the native OpenCode v2 adapter and the ACP v1/v2 adapters.
//! Spike evidence (v2.3.2, #248) shows v2 permission requests use a decision
//! vocabulary (`reject|once|always`) rather than provider option IDs, while ACP
//! carries provider option IDs; the types here carry both without guessing
//! semantics. The per-path predicates and verification status are recorded in
//! `docs/agents.md` under "Permission evidence matrix".

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{BatchId, ChannelId, MemberId, Millis};

/// Chaos Control's stable identifier for one approval request.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ApprovalId(pub Arc<str>);

impl ApprovalId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ApprovalId {
    fn from(value: String) -> Self {
        ApprovalId(Arc::from(value))
    }
}

impl From<&str> for ApprovalId {
    fn from(value: &str) -> Self {
        ApprovalId(Arc::from(value))
    }
}

static NEXT_REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);

/// CC-owned request id for adapters that have no provider request reference of
/// their own (ACP uses the session id as its provider ref). The nanosecond
/// clock keeps ids distinct across restarts; the counter keeps them distinct
/// when several requests arrive in the same instant.
pub fn next_request_id(provider: &str, session_id: &str) -> ApprovalId {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let seq = NEXT_REQUEST_SEQ.fetch_add(1, Ordering::Relaxed);
    ApprovalId::from(format!("{provider}:{session_id}:{nanos}:{seq}"))
}

/// The provider that raised an approval request.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalProvider {
    OpenCodeV2,
    #[serde(untagged)]
    Other(Arc<str>),
}

impl ApprovalProvider {
    pub fn as_str(&self) -> &str {
        match self {
            ApprovalProvider::OpenCodeV2 => "opencode_v2",
            ApprovalProvider::Other(value) => value,
        }
    }
}

/// The provider session whose unresolved approvals a transport failure affects.
/// An adapter must scope session-level fail-closed cleanup with this, so ending
/// one agent's session cannot cancel another agent's pending requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalScope {
    pub provider: ApprovalProvider,
    pub session_id: Arc<str>,
}

impl ApprovalScope {
    pub fn new(provider: ApprovalProvider, session_id: impl Into<Arc<str>>) -> Self {
        Self {
            provider,
            session_id: session_id.into(),
        }
    }
}

/// A provider-supplied selectable option (ACP-style).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOption {
    /// Provider option identifier; must be passed back verbatim when selected.
    pub id: Arc<str>,
    pub label: Option<Arc<str>>,
    /// Provider-specific kind/semantics label, if exposed.
    pub kind: Option<Arc<str>>,
    /// Raw provider payload for evidence/debugging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

/// Verified choices the user/CC may select for a request.
///
/// Adapters must not invent choices. For v2, the spike shows a fixed decision
/// vocabulary (`reject|once|always`) with no option IDs; represent that as a
/// vocabulary derived from provider evidence, not synthetic UI options.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApprovalChoices {
    /// Provider supplied explicit selectable options (e.g. ACP permission options).
    ProviderOptions { options: Vec<ProviderOption> },
    /// Provider accepts a verified decision vocabulary/token set (e.g. v2).
    DecisionVocabulary {
        /// Allowed decision tokens, in provider-meaningful order when known.
        decisions: Vec<Arc<str>>,
        /// Raw provider payload describing choices/semantics, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw: Option<Value>,
    },
}

impl ApprovalChoices {
    /// The provider's one-time allow choice (ACP `allow_once` option id, or
    /// the v2 `once` token), if the provider offered one.
    pub fn allow_once_choice(&self) -> Option<Arc<str>> {
        match self {
            ApprovalChoices::DecisionVocabulary { decisions, .. } => decisions
                .iter()
                .find(|candidate| candidate.as_ref() == "once")
                .cloned(),
            ApprovalChoices::ProviderOptions { options } => options
                .iter()
                .find(|option| option.kind.as_deref() == Some("allow_once"))
                .map(|option| option.id.clone()),
        }
    }

    /// The provider's own lasting allow option (which CC records as a rule
    /// instead of handing the harness memory), if offered.
    pub fn allow_always_choice(&self) -> Option<Arc<str>> {
        match self {
            ApprovalChoices::DecisionVocabulary { decisions, .. } => decisions
                .iter()
                .find(|candidate| candidate.as_ref() == "always")
                .cloned(),
            ApprovalChoices::ProviderOptions { options } => options
                .iter()
                .find(|option| option.kind.as_deref() == Some("allow_always"))
                .map(|option| option.id.clone()),
        }
    }

    /// The provider's one-time reject choice.
    pub fn reject_once_choice(&self) -> Option<Arc<str>> {
        match self {
            ApprovalChoices::DecisionVocabulary { decisions, .. } => decisions
                .iter()
                .find(|candidate| candidate.as_ref() == "reject")
                .cloned(),
            ApprovalChoices::ProviderOptions { options } => options
                .iter()
                .find(|option| option.kind.as_deref() == Some("reject_once"))
                .map(|option| option.id.clone()),
        }
    }

    /// The provider's reject choice, preferring the one-time one.
    pub fn reject_choice(&self) -> Option<Arc<str>> {
        self.reject_once_choice().or_else(|| match self {
            ApprovalChoices::DecisionVocabulary { decisions, .. } => decisions
                .iter()
                .find(|candidate| candidate.as_ref() != "once" && candidate.as_ref() != "always")
                .cloned(),
            ApprovalChoices::ProviderOptions { options } => options
                .iter()
                .find(|option| option.kind.as_deref() == Some("reject_always"))
                .map(|option| option.id.clone()),
        })
    }

    /// The provider's lasting reject choice, if it has one distinct from the
    /// one-time reject.
    pub fn reject_always_choice(&self) -> Option<Arc<str>> {
        match self {
            ApprovalChoices::DecisionVocabulary { .. } => None,
            ApprovalChoices::ProviderOptions { options } => options
                .iter()
                .find(|option| option.kind.as_deref() == Some("reject_always"))
                .map(|option| option.id.clone()),
        }
    }

    /// Whether `choice` is the provider's lasting allow option.
    pub fn is_always_choice(&self, choice: &str) -> bool {
        self.allow_always_choice()
            .is_some_and(|candidate| candidate.as_ref() == choice)
    }

    /// Whether `choice` is the provider's lasting reject option.
    pub fn is_reject_always_choice(&self, choice: &str) -> bool {
        self.reject_always_choice()
            .is_some_and(|candidate| candidate.as_ref() == choice)
    }

    pub fn contains_choice(&self, choice: &str) -> bool {
        match self {
            ApprovalChoices::DecisionVocabulary { decisions, .. } => decisions
                .iter()
                .any(|candidate| candidate.as_ref() == choice),
            ApprovalChoices::ProviderOptions { options } => {
                options.iter().any(|option| option.id.as_ref() == choice)
            }
        }
    }

    /// A readable label for a provider choice id.
    pub fn choice_label(&self, id: &str) -> String {
        match self {
            ApprovalChoices::DecisionVocabulary { .. } => match id {
                "once" => "Allow once".into(),
                "always" => "Always allow".into(),
                "reject" => "Reject".into(),
                other => other.into(),
            },
            ApprovalChoices::ProviderOptions { options } => {
                if let Some(option) = options.iter().find(|option| option.id.as_ref() == id) {
                    if let Some(label) = &option.label {
                        return label.to_string();
                    }
                    return match option.kind.as_deref() {
                        Some("allow_once") => "Allow once".into(),
                        Some("allow_always") => "Always allow".into(),
                        Some("reject_once") => "Reject".into(),
                        Some("reject_always") => "Always reject".into(),
                        _ => id.into(),
                    };
                }
                id.into()
            }
        }
    }
}

/// CC-owned choice tokens the approval card uses for grants. The broker maps
/// them to a provider-honored one-time choice before any adapter sees them.
pub const GRANT_ONCE: &str = "grant:once";
pub const GRANT_SESSION: &str = "grant:session";
pub const GRANT_COMMAND_FAMILY_SESSION: &str = "grant:command-family-session";
pub const GRANT_ALWAYS: &str = "grant:always";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardChoice {
    pub id: Arc<str>,
    pub label: Arc<str>,
}

/// The choices an approval card offers (STRM-1012).
///
/// A grantable request offers allow once / exact-session / command-family /
/// always plus the provider's reject choice: session, family and always grants
/// are remembered by Chaos Control and the harness gets a one-time answer.
/// Everything else (protected paths, delegated work) shows only the provider's
/// one-time choices, so it asks every time.
pub fn card_choices(request: &ApprovalRequest) -> Vec<CardChoice> {
    if request.grantable {
        let mut choices = vec![
            CardChoice {
                id: Arc::from(GRANT_ONCE),
                label: Arc::from("Allow once"),
            },
            CardChoice {
                id: Arc::from(GRANT_SESSION),
                label: Arc::from("Allow for this session"),
            },
        ];
        if let Some(pattern) = crate::approval_rules::command_family_pattern(request) {
            choices.push(CardChoice {
                id: Arc::from(GRANT_COMMAND_FAMILY_SESSION),
                label: Arc::from(format!("Allow this command family ({pattern})")),
            });
        }
        choices.push(CardChoice {
            id: Arc::from(GRANT_ALWAYS),
            label: Arc::from("Always allow (Chaos Control rule)"),
        });
        if let Some(reject) = request.choices.reject_choice() {
            choices.push(CardChoice {
                id: reject.clone(),
                label: Arc::from(request.choices.choice_label(&reject)),
            });
        }
        return choices;
    }
    match &request.choices {
        ApprovalChoices::DecisionVocabulary { decisions, .. } => decisions
            .iter()
            .filter(|id| id.as_ref() != "always")
            .map(|id| CardChoice {
                id: id.clone(),
                label: Arc::from(request.choices.choice_label(id)),
            })
            .collect(),
        ApprovalChoices::ProviderOptions { options } => options
            .iter()
            .filter(|option| {
                !matches!(
                    option.kind.as_deref(),
                    Some("allow_always" | "reject_always")
                )
            })
            .map(|option| CardChoice {
                id: option.id.clone(),
                label: Arc::from(request.choices.choice_label(&option.id)),
            })
            .collect(),
    }
}

/// The exact step the user is approving: the command when exposed, else the
/// exposed target paths, else the summary/tool name.
pub fn exact_step(request: &ApprovalRequest) -> Option<String> {
    if let Some(command) = crate::approval_rules::extract_command(request) {
        return Some(format!("command: {command}"));
    }
    if let Some(context) = &request.context
        && let Some(policy) = context.get("path_policy")
        && let Ok(classification) =
            serde_json::from_value::<crate::protected_paths::PathClassification>(policy.clone())
        && !classification.targets.is_empty()
    {
        return Some(format!("paths: {}", classification.targets.join(", ")));
    }
    request
        .operation
        .summary
        .as_ref()
        .map(|summary| summary.to_string())
        .or_else(|| {
            request
                .operation
                .tool_name
                .as_ref()
                .map(|tool| tool.to_string())
        })
}

/// Operation details for an approval request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOperation {
    /// Provider action/category (e.g. v2 `action`: `shell`, `read`).
    pub action: Arc<str>,
    pub tool_name: Option<Arc<str>>,
    pub summary: Option<Arc<str>>,
    /// Exact operation arguments/input when known. For v2, may require
    /// correlation with tool-call events keyed by permission `source.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    /// Raw provider payload for evidence (e.g. full `permission.asked` data).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

/// A CC-owned approval request raised by an adapter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub cc_request_id: ApprovalId,
    pub provider: ApprovalProvider,
    /// Provider's own request reference/id required to reply (e.g. v2 permission id).
    pub provider_request_ref: Arc<str>,
    /// Provider/native session identifier (e.g. v2 sessionID).
    pub session_id: Arc<str>,
    pub agent: MemberId,
    pub channel: ChannelId,
    /// The turn/batch this request belongs to, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<BatchId>,
    pub operation: ApprovalOperation,
    pub choices: ApprovalChoices,
    pub requested_at: Millis,
    /// Additional correlation/context (e.g. v2 `source`, child/subagent origin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    /// Set by the broker when this request may be remembered as a CC-owned
    /// grant (STRM-925). Protected paths and delegated work leave this false
    /// and always ask.
    #[serde(default)]
    pub grantable: bool,
}

/// Why an approval could not produce a provider reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalResolution {
    Lost,
    Timeout,
    Disconnect,
    Cancelled,
}

/// The decision CC returns to the adapter for one request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ApprovalDecisionKind {
    /// A provider-honored choice, passed back verbatim in provider-expected form
    /// (option id for ACP-style providers, decision token for v2).
    Selected { choice: Arc<str> },
    /// No provider reply may be sent; adapter must fail closed without replay.
    NotResolved { resolution: ApprovalResolution },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDecision {
    pub cc_request_id: ApprovalId,
    pub decision: ApprovalDecisionKind,
    pub decided_at: Millis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Arc<str>>,
}

/// Final/outcome state recorded for an approval request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOutcomeState {
    /// Provider reply sent indicating allow/once/always (or equivalent allow choice).
    Allowed,
    /// Provider reply sent indicating deny/reject/decline.
    Denied,
    /// Provider reply was sent; the operation's outcome is unknown.
    Sent,
    /// No provider reply was sent (fail-closed); operation must not be treated as approved.
    NotSent,
    /// Request handling failed (e.g. transport/protocol error) without a safe approval.
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOutcome {
    pub cc_request_id: ApprovalId,
    pub state: ApprovalOutcomeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_reply: Option<Value>,
    /// Best-known execution effect (e.g. ran/blocked/error), when observable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_effect: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Arc<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<Millis>,
}

/// Broker/authority that owns approval request state and user decisions.
///
/// Adapters call this to request and resolve provider permission prompts.
/// Implementations must enforce one-shot decisions per request, correlation, and
/// fail-closed behavior for unresolved/lost requests.
pub trait ApprovalBroker: Send + Sync {
    /// Register a request and await a decision or fail-closed resolution.
    ///
    /// The returned decision must be idempotent for the same `cc_request_id`.
    fn request_decision(
        &self,
        request: ApprovalRequest,
    ) -> BoxFuture<'_, Result<ApprovalDecision, ApprovalBrokerError>>;

    /// Record the outcome after attempting (or refusing) to reply/execute.
    fn record_outcome(
        &self,
        outcome: ApprovalOutcome,
    ) -> BoxFuture<'_, Result<(), ApprovalBrokerError>>;

    /// Fail closed all requests unresolved by this broker on transport loss.
    fn cancel_pending(
        &self,
        _resolution: ApprovalResolution,
    ) -> BoxFuture<'_, Result<(), ApprovalBrokerError>> {
        Box::pin(async { Ok(()) })
    }

    /// Fail closed only the unresolved requests of one provider session.
    fn cancel_pending_for(
        &self,
        _scope: ApprovalScope,
        resolution: ApprovalResolution,
    ) -> BoxFuture<'_, Result<(), ApprovalBrokerError>> {
        self.cancel_pending(resolution)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalBrokerError {
    pub message: Arc<str>,
}

impl ApprovalBrokerError {
    pub fn new(message: impl Into<Arc<str>>) -> Self {
        ApprovalBrokerError {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ApprovalBrokerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ApprovalBrokerError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[tokio::test]
    async fn concurrent_request_ids_do_not_collide() {
        let tasks: Vec<_> = (0..256)
            .map(|_| tokio::spawn(async { next_request_id("acp_v1", "s1") }))
            .collect();
        let mut ids = HashSet::new();
        for task in tasks {
            let id = task.await.unwrap();
            assert!(id.as_str().starts_with("acp_v1:s1:"));
            assert!(ids.insert(id), "duplicate approval request id");
        }
        assert_eq!(ids.len(), 256);
    }
}
