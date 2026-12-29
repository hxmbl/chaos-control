//! Contract probe for the harness event fields each mapper reads (STRM-1003).
//!
//! Adapters map a versioned wire format to [`chaos_core::adapter::AgentEvent`]
//! by reading exact field names. A rename degrades silently: OpenCode 2.5.1
//! moved the tool name to `session.tool.input.started.name` while the native
//! mapper still read `session.tool.called.tool`, so tool calls showed up as
//! `kind=other` with no error.
//!
//! Each fixture below is a small, scrubbed set of event envelopes recorded
//! from one harness and transport. The contract lists the field paths the
//! adapter's mapper reads for each event. When a fixture is refreshed from a
//! newer harness, a missing field fails the test and prints every field the
//! frame actually has, so the mapper can be updated with the wire change.
//!
//! Fixtures (scrubbed of local paths, session ids and credentials):
//! - `opencode-native-sse.ndjson`: OpenCode 2.6.7 `opencode serve` `/api/event`
//!   frames (each line is the SSE `data` JSON object). Tool, text and
//!   execution events match a live recording; failure, permission and form
//!   envelopes follow the 2.6.7 OpenAPI schema.
//! - `opencode-acp.ndjson`: OpenCode 2.6.7 `opencode acp` v1 session updates
//!   (the permission request is a minimal ACP v1 envelope).
//! - `vibe-acp.ndjson`: vibe-acp 3.2.9 v1 session updates (`usage_update` is
//!   recorded; the ACP v1 tool/text/permission envelopes are the adapter's
//!   shared shape).
//!
//! ACP frames are the agent's JSON-RPC messages, one per line.

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde_json::Value;

struct Contract {
    name: &'static str,
    fixture: &'static str,
    /// `(event name, field paths the mapper reads)`.
    ///
    /// Native event names are the top-level `type`; ACP `session/update`
    /// events use their `sessionUpdate` value, other ACP methods use the
    /// method name.
    events: &'static [(&'static str, &'static [&'static str])],
}

const ACP_AGENT_MESSAGE_CHUNK: (&str, &[&str]) = (
    "agent_message_chunk",
    &[
        "params.sessionId",
        "params.update.sessionUpdate",
        "params.update.content.type",
        "params.update.content.text",
    ],
);

const ACP_AGENT_THOUGHT_CHUNK: (&str, &[&str]) = (
    "agent_thought_chunk",
    &[
        "params.sessionId",
        "params.update.sessionUpdate",
        "params.update.content.type",
    ],
);

const ACP_TOOL_CALL: (&str, &[&str]) = (
    "tool_call",
    &[
        "params.sessionId",
        "params.update.sessionUpdate",
        "params.update.toolCallId",
        "params.update.name",
        "params.update.title",
        "params.update.kind",
        "params.update.locations",
        "params.update.rawInput",
    ],
);

const ACP_TOOL_CALL_UPDATE: (&str, &[&str]) = (
    "tool_call_update",
    &[
        "params.sessionId",
        "params.update.sessionUpdate",
        "params.update.toolCallId",
        "params.update.title",
        "params.update.kind",
        "params.update.locations",
        "params.update.rawInput",
    ],
);

const ACP_REQUEST_PERMISSION: (&str, &[&str]) = (
    "session/request_permission",
    &[
        "params.sessionId",
        "params.toolCall.toolCallId",
        "params.toolCall.name",
        "params.toolCall.title",
        "params.toolCall.kind",
        "params.toolCall.locations",
        "params.toolCall.rawInput",
        "params.options",
    ],
);

const CONTRACTS: &[Contract] = &[
    Contract {
        name: "opencode-native-sse",
        fixture: "opencode-native-sse.ndjson",
        events: &[
            ("session.reasoning.started", &["data.sessionID"]),
            (
                "session.tool.input.started",
                &["data.sessionID", "data.id", "data.name"],
            ),
            (
                "session.tool.called",
                &["data.sessionID", "data.id", "data.input"],
            ),
            ("session.text.delta", &["data.sessionID", "data.delta"]),
            ("session.text.ended", &["data.sessionID", "data.text"]),
            ("session.execution.succeeded", &["data.sessionID"]),
            (
                "session.execution.failed",
                &["data.sessionID", "data.error"],
            ),
            ("session.execution.interrupted", &["data.sessionID"]),
            (
                "permission.asked",
                &[
                    "data.sessionID",
                    "data.id",
                    "data.action",
                    "data.resources",
                    "data.source.type",
                    "data.source.id",
                ],
            ),
            ("form.created", &["data.form.sessionID", "data.form.id"]),
        ],
    },
    Contract {
        name: "opencode-acp",
        fixture: "opencode-acp.ndjson",
        events: &[
            ACP_AGENT_MESSAGE_CHUNK,
            ACP_AGENT_THOUGHT_CHUNK,
            ACP_TOOL_CALL,
            ACP_TOOL_CALL_UPDATE,
            (
                "usage_update",
                &[
                    "params.sessionId",
                    "params.update.sessionUpdate",
                    "params.update.used",
                    "params.update.size",
                    "params.update.cost.amount",
                    "params.update.cost.currency",
                ],
            ),
            ACP_REQUEST_PERMISSION,
        ],
    },
    Contract {
        name: "vibe-acp",
        fixture: "vibe-acp.ndjson",
        events: &[
            ACP_AGENT_MESSAGE_CHUNK,
            ACP_AGENT_THOUGHT_CHUNK,
            ACP_TOOL_CALL,
            ACP_TOOL_CALL_UPDATE,
            (
                "usage_update",
                &[
                    "params.sessionId",
                    "params.update.sessionUpdate",
                    "params.update.used",
                    "params.update.size",
                ],
            ),
            ACP_REQUEST_PERMISSION,
        ],
    },
];

fn read_frames(fixture: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/contracts")
        .join(fixture);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("{}: invalid JSON line {line:?}: {e}", path.display()))
        })
        .collect()
}

fn event_name(contract: &Contract, frame: &Value) -> String {
    if contract.name == "opencode-native-sse" {
        return frame
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("<missing type>")
            .to_owned();
    }
    match frame.get("method").and_then(Value::as_str) {
        Some("session/update") => frame["params"]["update"]["sessionUpdate"]
            .as_str()
            .unwrap_or("<missing sessionUpdate>")
            .to_owned(),
        Some(method) => method.to_owned(),
        None => "<missing method>".to_owned(),
    }
}

fn field_path<'a>(frame: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(frame, |value, key| value.get(key))
}

/// Every path present in a frame, e.g. `data.sessionID, data.id, data.input.path`.
fn present_fields(value: &Value, prefix: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                match child {
                    Value::Object(_) => present_fields(child, &path, out),
                    Value::Array(_) => out.push(format!("{path}[]")),
                    _ => out.push(path),
                }
            }
        }
        _ => out.push(prefix.to_owned()),
    }
}

#[test]
fn fixtures_carry_every_field_the_mappers_read() {
    for contract in CONTRACTS {
        let frames = read_frames(contract.fixture);
        let mut seen = BTreeSet::new();
        for frame in &frames {
            let name = event_name(contract, frame);
            let Some((_, fields)) = contract
                .events
                .iter()
                .find(|(contract_event, _)| *contract_event == name)
            else {
                let mut present = Vec::new();
                present_fields(frame, "", &mut present);
                present.sort();
                panic!(
                    "{}: fixture has event `{name}` with no contract entry\n  \
                     present fields: {}\n  contract: {}",
                    contract.name,
                    present.join(", "),
                    contract.fixture,
                );
            };
            for field in *fields {
                if field_path(frame, field).is_none() {
                    let mut present = Vec::new();
                    present_fields(frame, "", &mut present);
                    present.sort();
                    panic!(
                        "{}: `{name}` is missing mapper field `{field}`\n  \
                         fields actually present: {}\n  fixture: {}",
                        contract.name,
                        present.join(", "),
                        contract.fixture,
                    );
                }
            }
            seen.insert(name);
        }
        for (name, _) in contract.events {
            assert!(
                seen.contains(*name),
                "{}: fixture {} has no `{name}` event",
                contract.name,
                contract.fixture,
            );
        }
    }
}

/// The ACP adapters deserialize the raw frames into the shared ACP v1 schema.
/// A renamed field would otherwise fall back to `DefaultOnError` defaults
/// (for example `ToolKind::Other`) without an error; this proves the fixture
/// fields still fill the typed values the mappers read.
#[test]
fn acp_fixtures_parse_as_the_typed_session_events() {
    use agent_client_protocol::v1::schema::{
        ContentBlock, RequestPermissionRequest, SessionNotification, SessionUpdate, ToolKind,
    };

    for contract in CONTRACTS
        .iter()
        .filter(|contract| contract.name != "opencode-native-sse")
    {
        for frame in read_frames(contract.fixture) {
            match frame["method"].as_str() {
                Some("session/update") => {
                    let notification: SessionNotification =
                        serde_json::from_value(frame["params"].clone())
                            .unwrap_or_else(|e| panic!("{}: {e}\nframe: {frame}", contract.name));
                    match notification.update {
                        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
                            ContentBlock::Text(text) => assert_eq!(text.text, "done"),
                            other => panic!("{}: unexpected content {other:?}", contract.name),
                        },
                        SessionUpdate::AgentThoughtChunk(_) => {}
                        SessionUpdate::ToolCall(call) => {
                            assert_eq!(call.tool_call_id.0.to_string(), "call_contract");
                            assert_eq!(call.title, "execute");
                            assert_eq!(call.name.as_deref(), Some("execute"));
                            assert!(matches!(call.kind, ToolKind::Execute | ToolKind::Other));
                            assert!(call.raw_input.is_some());
                        }
                        SessionUpdate::ToolCallUpdate(update) => {
                            assert_eq!(update.tool_call_id.0.to_string(), "call_contract");
                            assert_eq!(update.fields.title.as_deref(), Some("execute"));
                            assert!(matches!(
                                update.fields.kind,
                                Some(ToolKind::Execute | ToolKind::Other)
                            ));
                            assert!(update.fields.raw_input.is_some());
                        }
                        SessionUpdate::UsageUpdate(update) => {
                            let expected_used = if contract.name == "opencode-acp" {
                                11512
                            } else {
                                0
                            };
                            assert_eq!(update.used, expected_used);
                            assert!(update.size > 0);
                        }
                        other => panic!("{}: unexpected update {other:?}", contract.name),
                    }
                }
                Some("session/request_permission") => {
                    let request: RequestPermissionRequest =
                        serde_json::from_value(frame["params"].clone())
                            .unwrap_or_else(|e| panic!("{}: {e}\nframe: {frame}", contract.name));
                    assert_eq!(
                        request.tool_call.tool_call_id.0.to_string(),
                        "call_contract"
                    );
                    assert!(request.tool_call.fields.raw_input.is_some());
                    assert!(!request.options.is_empty());
                }
                other => panic!("{}: unexpected ACP method {other:?}", contract.name),
            }
        }
    }
}
