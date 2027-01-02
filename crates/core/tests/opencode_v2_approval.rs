use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::Query,
    http::StatusCode,
    routing::{delete, get, post},
};
use chaos_core::{
    adapter::{AgentAdapter, AgentEvent, ChatToolsEndpoint, EventSink, OpenSession},
    approval::{
        ApprovalBroker, ApprovalBrokerError, ApprovalDecision, ApprovalDecisionKind, ApprovalId,
        ApprovalOutcome, ApprovalOutcomeState, ApprovalRequest,
    },
    opencode_v2::{OpenCodeV2Adapter, OpenCodeV2Config},
    types::{BatchId, ChannelId, MemberId},
};
use futures::StreamExt;
use futures::future::BoxFuture;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

struct TestApprovalBroker {
    requests: mpsc::UnboundedSender<ApprovalRequest>,
    decision: std::sync::Mutex<Option<oneshot::Receiver<ApprovalDecisionKind>>>,
    outcomes: mpsc::UnboundedSender<ApprovalOutcome>,
}

impl ApprovalBroker for TestApprovalBroker {
    fn request_decision(
        &self,
        request: ApprovalRequest,
    ) -> BoxFuture<'_, Result<ApprovalDecision, ApprovalBrokerError>> {
        let requests = self.requests.clone();
        let decision = self
            .decision
            .lock()
            .expect("decision lock")
            .take()
            .expect("one approval request");
        Box::pin(async move {
            requests
                .send(request.clone())
                .map_err(|_| ApprovalBrokerError::new("request receiver closed"))?;
            let decision = decision
                .await
                .map_err(|_| ApprovalBrokerError::new("decision sender closed"))?;
            Ok(ApprovalDecision {
                cc_request_id: request.cc_request_id,
                decision,
                decided_at: 2,
                actor: Some(Arc::from("tester")),
            })
        })
    }

    fn record_outcome(
        &self,
        outcome: ApprovalOutcome,
    ) -> BoxFuture<'_, Result<(), ApprovalBrokerError>> {
        let outcomes = self.outcomes.clone();
        Box::pin(async move {
            outcomes
                .send(outcome)
                .map_err(|_| ApprovalBrokerError::new("outcome receiver closed"))
        })
    }
}

#[tokio::test]
async fn v2_permission_uses_correlated_arguments_and_fails_closed_when_unresolved() {
    for (choice, expected_state) in [
        (Some("once"), ApprovalOutcomeState::Allowed),
        (Some("reject"), ApprovalOutcomeState::Denied),
        (None, ApprovalOutcomeState::NotSent),
    ] {
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let (choice_tx, choice_rx) = oneshot::channel();
        let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
        let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
        let app = Router::new()
            .route(
                "/api/session",
                post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
            )
            .route(
                "/api/event",
                get(|| async {
                    let body = concat!(
                        "data: {\"type\":\"session.tool.input.ended\",\"data\":",
                        "{\"sessionID\":\"s1\",\"id\":\"tool-1\",\"input\":{\"command\":\"echo SAFE\"}}}\n\n",
                        "data: {\"type\":\"permission.asked\",\"data\":",
                        "{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"shell\",",
                        "\"resources\":[\"echo SAFE\"],\"save\":[\"echo *\"],",
                        "\"source\":{\"type\":\"tool\",\"messageID\":\"m1\",\"id\":\"tool-1\"}}}\n\n"
                    );
                    ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], body)
                }),
            )
            .route(
                "/api/session/s1/permission/p1/reply",
                post({
                    let reply_tx = reply_tx.clone();
                    move |Json(body): Json<Value>| {
                        let reply_tx = reply_tx.clone();
                        async move {
                            let _ = reply_tx.send(body);
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let broker = Arc::new(TestApprovalBroker {
            requests: request_tx,
            decision: std::sync::Mutex::new(Some(choice_rx)),
            outcomes: outcome_tx,
        });
        let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
            command: "opencode".into(),
            args: Vec::new(),
            env: Vec::new(),
            server_url: Some(format!("http://{addr}")),
            server_password: None,
            model: None,
        });
        let session = adapter
            .open(OpenSession {
                agent: MemberId(7),
                channel: ChannelId(4),
                handle: "tester".into(),
                cwd: std::env::temp_dir(),
                chat_tools: ChatToolsEndpoint {
                    url: String::new(),
                    token: String::new(),
                    bridge: None,
                },
                events: EventSink::new(|_| {}),
                approval_broker: Some(broker),
                protected_paths: Default::default(),
                project: None,
            })
            .await
            .expect("open session");

        let request = tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
            .await
            .expect("approval request arrives")
            .expect("request channel open");
        assert_eq!(request.cc_request_id, ApprovalId::from("opencode-v2:s1:p1"));
        assert_eq!(request.agent, MemberId(7));
        assert_eq!(request.channel, ChannelId(4));
        assert_eq!(request.operation.action.as_ref(), "shell");
        assert_eq!(request.operation.summary.as_deref(), Some("echo SAFE"));
        assert_eq!(
            request.operation.arguments,
            Some(serde_json::json!({"command":"echo SAFE"}))
        );
        assert_eq!(request.context.as_ref().unwrap()["id"], "tool-1");
        let policy = &request.context.as_ref().unwrap()["path_policy"];
        assert_eq!(policy["decision"], Value::String("approval".into()));
        assert_eq!(
            policy["reason"],
            Value::String("unclassified_operation".into())
        );

        let decision = match choice {
            Some(choice) => ApprovalDecisionKind::Selected {
                choice: Arc::from(choice),
            },
            None => ApprovalDecisionKind::NotResolved {
                resolution: chaos_core::approval::ApprovalResolution::Cancelled,
            },
        };
        choice_tx.send(decision).unwrap();
        if let Some(choice) = choice {
            let reply = tokio::time::timeout(Duration::from_secs(2), reply_rx.recv())
                .await
                .expect("provider reply arrives")
                .expect("reply channel open");
            assert_eq!(reply["decision"], choice);
        } else {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), reply_rx.recv())
                    .await
                    .is_err(),
                "unresolved approval must not reply to the provider"
            );
        }
        let outcome = tokio::time::timeout(Duration::from_secs(2), outcome_rx.recv())
            .await
            .expect("outcome arrives")
            .expect("outcome channel open");
        assert_eq!(outcome.cc_request_id, request.cc_request_id);
        assert_eq!(outcome.state, expected_state);
        session.close().await;
    }
}

#[tokio::test]
async fn v2_permission_mediates_non_shell_actions_when_asked() {
    for (action, resources, arguments, expected_decision, expected_reason) in [
        (
            "read",
            serde_json::json!(["/tmp/a.txt"]),
            serde_json::json!({"path":"/tmp/a.txt"}),
            "allow",
            None,
        ),
        (
            "edit",
            serde_json::json!(["/tmp/a.txt"]),
            serde_json::json!({"path":"/tmp/a.txt","old":"a","new":"b"}),
            "allow",
            None,
        ),
        (
            "write",
            serde_json::json!(["/tmp/a.txt"]),
            serde_json::json!({"path":"/tmp/a.txt","content":"hi"}),
            "allow",
            None,
        ),
        (
            "delete",
            serde_json::json!(["/tmp/a.txt"]),
            serde_json::json!({"path":"/tmp/a.txt"}),
            "allow",
            None,
        ),
        (
            "read",
            serde_json::json!([".env"]),
            serde_json::json!({"path":".env"}),
            "approval",
            Some("secret_path"),
        ),
        (
            "edit",
            serde_json::json!([".github/workflows/ci.yml"]),
            serde_json::json!({"path":".github/workflows/ci.yml"}),
            "approval",
            Some("protected_path"),
        ),
        (
            "read",
            serde_json::json!([]),
            serde_json::json!({}),
            "approval",
            Some("unknown_path"),
        ),
        (
            "mcp",
            serde_json::json!(["server.tool"]),
            serde_json::json!({"server":"server","tool":"tool"}),
            "approval",
            Some("unclassified_operation"),
        ),
    ] {
        let (request_tx, mut request_rx) = mpsc::unbounded_channel();
        let (choice_tx, choice_rx) = oneshot::channel();
        let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
        let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
        let action_str = action.to_string();
        let resources_str = resources.to_string();
        let args_str = arguments.to_string();
        let body = format!(
            concat!(
                "data: {{\"type\":\"session.tool.input.ended\",\"data\":",
                "{{\"sessionID\":\"s1\",\"id\":\"tool-1\",\"input\":{args}}}}}\n\n",
                "data: {{\"type\":\"permission.asked\",\"data\":",
                "{{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"{action}\",",
                "\"resources\":{resources},",
                "\"source\":{{\"type\":\"tool\",\"messageID\":\"m1\",\"id\":\"tool-1\"}}}}}}\n\n"
            ),
            args = args_str,
            action = action_str,
            resources = resources_str,
        );
        let app = Router::new()
            .route(
                "/api/session",
                post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
            )
            .route(
                "/api/event",
                get({
                    let body = body.clone();
                    move || {
                        let body = body.clone();
                        async move {
                            (
                                [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                                body,
                            )
                        }
                    }
                }),
            )
            .route(
                "/api/session/s1/permission/p1/reply",
                post({
                    let reply_tx = reply_tx.clone();
                    move |Json(body): Json<Value>| {
                        let reply_tx = reply_tx.clone();
                        async move {
                            let _ = reply_tx.send(body);
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let broker = Arc::new(TestApprovalBroker {
            requests: request_tx,
            decision: std::sync::Mutex::new(Some(choice_rx)),
            outcomes: outcome_tx,
        });
        let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
            command: "opencode".into(),
            args: Vec::new(),
            env: Vec::new(),
            server_url: Some(format!("http://{addr}")),
            server_password: None,
            model: None,
        });
        let session = adapter
            .open(OpenSession {
                agent: MemberId(7),
                channel: ChannelId(4),
                handle: "tester".into(),
                cwd: std::env::temp_dir(),
                chat_tools: ChatToolsEndpoint {
                    url: String::new(),
                    token: String::new(),
                    bridge: None,
                },
                events: EventSink::new(|_| {}),
                approval_broker: Some(broker),
                protected_paths: Default::default(),
                project: None,
            })
            .await
            .expect("open session");

        let request = tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
            .await
            .expect("approval request arrives")
            .expect("request channel open");
        assert_eq!(request.operation.action.as_ref(), action);
        assert_eq!(request.operation.arguments, Some(arguments.clone()));
        let policy = &request.context.as_ref().unwrap()["path_policy"];
        assert_eq!(policy["decision"], Value::String(expected_decision.into()));
        match expected_reason {
            Some(reason) => assert_eq!(policy["reason"], Value::String(reason.into())),
            None => assert!(
                policy.get("reason").is_none_or(Value::is_null),
                "reason should be absent: {policy}"
            ),
        }

        choice_tx
            .send(ApprovalDecisionKind::Selected {
                choice: Arc::from("once"),
            })
            .unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(2), reply_rx.recv())
            .await
            .expect("provider reply arrives")
            .expect("reply channel open");
        assert_eq!(reply["decision"], "once");
        let outcome = tokio::time::timeout(Duration::from_secs(2), outcome_rx.recv())
            .await
            .expect("outcome arrives")
            .expect("outcome channel open");
        assert_eq!(outcome.state, ApprovalOutcomeState::Allowed);
        session.close().await;
    }
}

#[tokio::test]
async fn v2_permission_reply_failure_records_failed() {
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (choice_tx, choice_rx) = oneshot::channel();
    let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/event",
            get(|| async {
                let body = concat!(
                    "data: {\"type\":\"permission.asked\",\"data\":",
                    "{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"shell\",",
                    "\"resources\":[\"echo SAFE\"]}}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        )
        .route(
            "/api/session/s1/permission/p1/reply",
            post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let broker = Arc::new(TestApprovalBroker {
        requests: request_tx,
        decision: std::sync::Mutex::new(Some(choice_rx)),
        outcomes: outcome_tx,
    });
    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(|_| {}),
            approval_broker: Some(broker),
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    let request = tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
        .await
        .expect("approval request arrives")
        .expect("request channel open");
    choice_tx
        .send(ApprovalDecisionKind::Selected {
            choice: Arc::from("once"),
        })
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), outcome_rx.recv())
        .await
        .expect("outcome arrives")
        .expect("outcome channel open");
    assert_eq!(outcome.cc_request_id, request.cc_request_id);
    assert_eq!(outcome.state, ApprovalOutcomeState::Failed);
    assert!(outcome.error.as_deref().unwrap_or("").contains("reply"));
    session.close().await;
}

#[tokio::test]
async fn v2_no_broker_emits_warning_and_does_not_reply() {
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let events: Arc<std::sync::Mutex<Vec<AgentEvent>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let events_sink = events.clone();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/event",
            get(|| async {
                let body = concat!(
                    "data: {\"type\":\"permission.asked\",\"data\":",
                    "{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"shell\",",
                    "\"resources\":[\"echo SAFE\"]}}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        )
        .route(
            "/api/session/s1/permission/p1/reply",
            post({
                let reply_tx = reply_tx.clone();
                move |Json(body): Json<Value>| {
                    let reply_tx = reply_tx.clone();
                    async move {
                        let _ = reply_tx.send(body);
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(move |e| events_sink.lock().unwrap().push(e)),
            approval_broker: None,
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    assert!(
        tokio::time::timeout(Duration::from_millis(300), reply_rx.recv())
            .await
            .is_err(),
        "no-broker approval must not reply to provider"
    );
    let saw_warning = events.lock().unwrap().iter().any(|e| {
        matches!(e, AgentEvent::Activity { label } if label.contains("approval broker unavailable"))
    });
    assert!(saw_warning, "expected fail-closed activity warning");
    session.close().await;
}

#[tokio::test]
async fn v2_permission_lost_resolution_records_not_sent() {
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (choice_tx, choice_rx) = oneshot::channel();
    let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/event",
            get(|| async {
                let body = concat!(
                    "data: {\"type\":\"permission.asked\",\"data\":",
                    "{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"shell\",",
                    "\"resources\":[\"echo SAFE\"]}}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        )
        .route(
            "/api/session/s1/permission/p1/reply",
            post({
                let reply_tx = reply_tx.clone();
                move |Json(body): Json<Value>| {
                    let reply_tx = reply_tx.clone();
                    async move {
                        let _ = reply_tx.send(body);
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let broker = Arc::new(TestApprovalBroker {
        requests: request_tx,
        decision: std::sync::Mutex::new(Some(choice_rx)),
        outcomes: outcome_tx,
    });
    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(|_| {}),
            approval_broker: Some(broker),
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    let request = tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
        .await
        .expect("approval request arrives")
        .expect("request channel open");
    choice_tx
        .send(ApprovalDecisionKind::NotResolved {
            resolution: chaos_core::approval::ApprovalResolution::Lost,
        })
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), reply_rx.recv())
            .await
            .is_err(),
        "lost approval must not reply to provider"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(2), outcome_rx.recv())
        .await
        .expect("outcome arrives")
        .expect("outcome channel open");
    assert_eq!(outcome.cc_request_id, request.cc_request_id);
    assert_eq!(outcome.state, ApprovalOutcomeState::NotSent);
    session.close().await;
}

#[tokio::test]
async fn v2_permission_timeout_resolution_records_not_sent() {
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (choice_tx, choice_rx) = oneshot::channel();
    let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/event",
            get(|| async {
                let body = concat!(
                    "data: {\"type\":\"permission.asked\",\"data\":",
                    "{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"shell\",",
                    "\"resources\":[\"echo SAFE\"]}}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        )
        .route(
            "/api/session/s1/permission/p1/reply",
            post({
                let reply_tx = reply_tx.clone();
                move |Json(body): Json<Value>| {
                    let reply_tx = reply_tx.clone();
                    async move {
                        let _ = reply_tx.send(body);
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let broker = Arc::new(TestApprovalBroker {
        requests: request_tx,
        decision: std::sync::Mutex::new(Some(choice_rx)),
        outcomes: outcome_tx,
    });
    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(|_| {}),
            approval_broker: Some(broker),
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    let request = tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
        .await
        .expect("approval request arrives")
        .expect("request channel open");
    choice_tx
        .send(ApprovalDecisionKind::NotResolved {
            resolution: chaos_core::approval::ApprovalResolution::Timeout,
        })
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), reply_rx.recv())
            .await
            .is_err(),
        "timeout approval must not reply to provider"
    );
    let outcome = tokio::time::timeout(Duration::from_secs(2), outcome_rx.recv())
        .await
        .expect("outcome arrives")
        .expect("outcome channel open");
    assert_eq!(outcome.cc_request_id, request.cc_request_id);
    assert_eq!(outcome.state, ApprovalOutcomeState::NotSent);
    session.close().await;
}

#[tokio::test]
async fn v2_no_mode_setting_requests_sent() {
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (choice_tx, choice_rx) = oneshot::channel();
    let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let seen_paths: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_paths_fallback = seen_paths.clone();
    let seen_paths_mcp = seen_paths.clone();
    let app = Router::new()
        .route(
            "/api/session",
            post({
                let seen = seen_paths.clone();
                move || {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push("/api/session".into());
                        Json(serde_json::json!({"data":{"id":"s1"}}))
                    }
                }
            }),
        )
        .route(
            "/api/experimental/mcp/{server}",
            axum::routing::put({
                move || {
                    let seen = seen_paths_mcp.clone();
                    async move {
                        seen.lock()
                            .unwrap()
                            .push("/api/experimental/mcp/{server}".into());
                        Json(serde_json::json!({ "data": {} }))
                    }
                }
            }),
        )
        .route(
            "/api/event",
            get({
                let seen = seen_paths.clone();
                move || {
                    let seen = seen.clone();
                    async move {
                        seen.lock().unwrap().push("/api/event".into());
                        let body = concat!(
                            "data: {\"type\":\"permission.asked\",\"data\":",
                            "{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"shell\",",
                            "\"resources\":[\"echo SAFE\"]}}\n\n"
                        );
                        (
                            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                            body,
                        )
                    }
                }
            }),
        )
        .route(
            "/api/session/s1/permission/p1/reply",
            post({
                let reply_tx = reply_tx.clone();
                let seen = seen_paths.clone();
                move |Json(body): Json<Value>| {
                    let reply_tx = reply_tx.clone();
                    let seen = seen.clone();
                    async move {
                        seen.lock()
                            .unwrap()
                            .push("/api/session/s1/permission/p1/reply".into());
                        let _ = reply_tx.send(body);
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        )
        .fallback(move |uri: axum::http::Uri| {
            let seen = seen_paths_fallback.clone();
            async move {
                seen.lock().unwrap().push(uri.path().to_string());
                StatusCode::NOT_FOUND
            }
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let broker = Arc::new(TestApprovalBroker {
        requests: request_tx,
        decision: std::sync::Mutex::new(Some(choice_rx)),
        outcomes: outcome_tx,
    });
    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(|_| {}),
            approval_broker: Some(broker),
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    let _request = tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
        .await
        .expect("approval request arrives")
        .expect("request channel open");
    choice_tx
        .send(ApprovalDecisionKind::Selected {
            choice: Arc::from("once"),
        })
        .unwrap();
    let _reply = tokio::time::timeout(Duration::from_secs(2), reply_rx.recv())
        .await
        .expect("provider reply arrives")
        .expect("reply channel open");
    let _outcome = tokio::time::timeout(Duration::from_secs(2), outcome_rx.recv())
        .await
        .expect("outcome arrives")
        .expect("outcome channel open");
    session.close().await;

    let paths = seen_paths.lock().unwrap().clone();
    assert!(
        !paths
            .iter()
            .any(|p| p.contains("set_mode") || p.split('/').any(|s| s == "mode")),
        "adapter must not send mode-setting requests: {paths:?}"
    );
}

#[tokio::test]
async fn v2_permission_not_auto_answered_without_user_decision() {
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (_choice_tx, choice_rx) = oneshot::channel::<ApprovalDecisionKind>();
    let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/event",
            get(|| async {
                let body = concat!(
                    "data: {\"type\":\"permission.asked\",\"data\":",
                    "{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"shell\",",
                    "\"resources\":[\"echo SAFE\"]}}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        )
        .route(
            "/api/session/s1/permission/p1/reply",
            post({
                let reply_tx = reply_tx.clone();
                move |Json(body): Json<Value>| {
                    let reply_tx = reply_tx.clone();
                    async move {
                        let _ = reply_tx.send(body);
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let broker = Arc::new(TestApprovalBroker {
        requests: request_tx,
        decision: std::sync::Mutex::new(Some(choice_rx)),
        outcomes: outcome_tx,
    });
    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(|_| {}),
            approval_broker: Some(broker),
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    let _request = tokio::time::timeout(Duration::from_secs(2), request_rx.recv())
        .await
        .expect("approval request arrives")
        .expect("request channel open");

    assert!(
        tokio::time::timeout(Duration::from_millis(300), reply_rx.recv())
            .await
            .is_err(),
        "permission request must not be auto-answered without a user decision"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), outcome_rx.recv())
            .await
            .is_err(),
        "no outcome should be recorded without a decision"
    );
    session.close().await;
}

#[tokio::test]
async fn v2_question_permission_is_denied_without_asking_the_user() {
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    // Hold the reply open until the test releases it, so the test can check
    // the activity is emitted before the HTTP reply completes.
    let release = Arc::new(tokio::sync::Notify::new());
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/event",
            get(|| async {
                let body = concat!(
                    "data: {\"type\":\"permission.asked\",\"data\":",
                    "{\"id\":\"p-question\",\"sessionID\":\"s1\",\"action\":\"question\",",
                    "\"resources\":[\"*\"]}}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        )
        .route(
            "/api/session/s1/permission/p-question/reply",
            post({
                let reply_tx = reply_tx.clone();
                let release = release.clone();
                move |Json(body): Json<Value>| {
                    let reply_tx = reply_tx.clone();
                    let release = release.clone();
                    async move {
                        let _ = reply_tx.send(body);
                        release.notified().await;
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(move |event| {
                let _ = event_tx.send(event);
            }),
            approval_broker: None,
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    let reply = tokio::time::timeout(Duration::from_secs(2), reply_rx.recv())
        .await
        .expect("question permission is answered")
        .expect("reply channel open");
    assert_eq!(
        reply["decision"], "reject",
        "the question tool must be denied, not left waiting for a user"
    );

    // The reply is still held open here, so the activity must already have
    // been emitted: a late one could overwrite the next turn's label.
    let mut activity = None;
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(500), event_rx.recv()).await
    {
        if let AgentEvent::Activity { label } = event {
            activity = Some(label);
            break;
        }
    }
    release.notify_one();
    let label = activity.expect("an activity label explains the denial before the reply completes");
    assert!(
        label.contains("not supported"),
        "activity should say questions are unsupported, got {label:?}"
    );
    session.close().await;
}

#[tokio::test]
async fn v2_question_form_is_dismissed_so_the_turn_can_continue() {
    let (dismiss_tx, mut dismiss_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/event",
            get(|| async {
                let body = concat!(
                    "data: {\"type\":\"form.created\",\"data\":{\"form\":",
                    "{\"id\":\"frm_1\",\"sessionID\":\"s1\",\"title\":\"Questions\",",
                    "\"fields\":[{\"key\":\"q0\",\"title\":\"Which one?\",",
                    "\"description\":\"Pick a direction\",\"type\":\"string\",",
                    "\"options\":[{\"value\":\"A\",\"label\":\"A\"}],\"custom\":true}]}}}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        )
        .route(
            "/api/session/s1/form/frm_1",
            delete({
                let dismiss_tx = dismiss_tx.clone();
                move |Query(query): Query<HashMap<String, String>>| {
                    let dismiss_tx = dismiss_tx.clone();
                    async move {
                        let _ = dismiss_tx.send(query);
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(move |event| {
                let _ = event_tx.send(event);
            }),
            approval_broker: None,
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    let query = tokio::time::timeout(Duration::from_secs(2), dismiss_rx.recv())
        .await
        .expect("the form is dismissed instead of waiting forever")
        .expect("dismiss channel open");
    let message = query.get("message").map(String::as_str).unwrap_or_default();
    assert!(
        message.contains("cannot display") && message.contains("continue"),
        "dismissal must tell the model to carry on without an answer, got {message:?}"
    );

    let mut activity = None;
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(100), event_rx.recv()).await
    {
        if let AgentEvent::Activity { label } = event {
            activity = Some(label);
        }
    }
    let label = activity.expect("an activity label explains the dismissal");
    assert!(
        label.contains("not supported"),
        "activity should say questions are unsupported, got {label:?}"
    );
    session.close().await;
}

/// Counts `POST /api/session/{id}/interrupt` calls.
fn interrupt_route(interrupts: Arc<std::sync::atomic::AtomicUsize>) -> axum::routing::MethodRouter {
    post(move || {
        let interrupts = interrupts.clone();
        async move {
            interrupts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Json(serde_json::json!({ "data": { "interrupted": true } }))
        }
    })
}

/// After a question reply fails for good, the session retires: OpenCode would
/// fold the next prompt into the execution still waiting on the question, and
/// that execution's terminal event would settle the next turn (STRM-855). It
/// reports `Exited` so the host opens a fresh session, and interrupts the
/// stuck execution so the server cancels the pending question.
async fn expect_retired(
    event_rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
    interrupts: &std::sync::atomic::AtomicUsize,
) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(event) = event_rx.recv().await {
            if let AgentEvent::Exited { .. } = event {
                return;
            }
        }
        panic!("event channel closed without the session exiting");
    })
    .await
    .expect("a session left waiting on a question is retired, not reused");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while interrupts.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the stuck execution is interrupted so the server cancels the question"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Serves one SSE frame after the test delivers a prompt, then keeps the stream
/// open so a turn failure cannot be mistaken for the stream closing.
async fn question_sse(
    prompted: Arc<tokio::sync::Notify>,
    frame: &'static str,
) -> axum::response::sse::Sse<
    impl futures::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
> {
    prompted.notified().await;
    let events = futures::stream::iter(vec![Ok::<_, std::convert::Infallible>(
        axum::response::sse::Event::default().data(frame),
    )])
    .chain(futures::stream::pending());
    axum::response::sse::Sse::new(events).keep_alive(axum::response::sse::KeepAlive::default())
}

#[tokio::test]
async fn v2_failed_question_dismissal_ends_the_turn_and_redacts_the_body() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let attempts = Arc::new(AtomicUsize::new(0));
    let interrupts = Arc::new(AtomicUsize::new(0));
    let prompted = Arc::new(tokio::sync::Notify::new());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/session/s1/prompt",
            post({
                let prompted = prompted.clone();
                move || {
                    let prompted = prompted.clone();
                    async move {
                        prompted.notify_one();
                        Json(serde_json::json!({ "data": {} }))
                    }
                }
            }),
        )
        .route(
            "/api/event",
            get({
                let prompted = prompted.clone();
                move || {
                    question_sse(
                        prompted.clone(),
                        r#"{"type":"form.created","data":{"form":{"id":"frm_1","sessionID":"s1","title":"Questions","fields":[]}}}"#,
                    )
                }
            }),
        )
        .route(
            "/api/session/s1/form/frm_1",
            delete({
                let attempts = attempts.clone();
                move || {
                    let attempts = attempts.clone();
                    async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "provider body: private question title",
                        )
                    }
                }
            }),
        )
        .route("/api/session/s1/interrupt", interrupt_route(interrupts.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(move |event| {
                let _ = event_tx.send(event);
            }),
            approval_broker: None,
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");
    session
        .deliver(BatchId(9), Arc::from("hello"))
        .await
        .expect("prompt accepted");

    let (turn, accepted, error) = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(event) = event_rx.recv().await {
            if let AgentEvent::TurnFailed {
                turn,
                accepted,
                error,
            } = event
            {
                return (turn, accepted, error);
            }
        }
        panic!("event channel closed without a turn failure");
    })
    .await
    .expect("a failed dismissal ends the turn instead of leaving it pending");

    assert_eq!(turn, BatchId(9));
    assert!(accepted, "the prompt was accepted before the form arrived");
    assert!(
        error.message.contains("dismiss question form frm_1"),
        "the failure should name the form: {:?}",
        error.message
    );
    assert!(
        !error.message.contains("private question title"),
        "provider response bodies must not reach the turn failure: {:?}",
        error.message
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "a dismissal is retried a bounded number of times before failing the turn"
    );
    expect_retired(&mut event_rx, &interrupts).await;
    session.close().await;
}

#[tokio::test]
async fn v2_failed_question_reject_ends_the_turn_and_redacts_the_body() {
    failed_question_reject_ends_the_turn_and_redacts(StatusCode::INTERNAL_SERVER_ERROR).await;
}

/// A 200 whose body is not JSON fails the reply too; its body is provider
/// text and must not reach the turn failure either (STRM-847).
#[tokio::test]
async fn v2_question_reject_with_a_non_json_ok_body_redacts_the_body() {
    failed_question_reject_ends_the_turn_and_redacts(StatusCode::OK).await;
}

async fn failed_question_reject_ends_the_turn_and_redacts(status: StatusCode) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let attempts = Arc::new(AtomicUsize::new(0));
    let interrupts = Arc::new(AtomicUsize::new(0));
    let prompted = Arc::new(tokio::sync::Notify::new());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/session/s1/prompt",
            post({
                let prompted = prompted.clone();
                move || {
                    let prompted = prompted.clone();
                    async move {
                        prompted.notify_one();
                        Json(serde_json::json!({ "data": {} }))
                    }
                }
            }),
        )
        .route(
            "/api/event",
            get({
                let prompted = prompted.clone();
                move || {
                    question_sse(
                        prompted.clone(),
                        r#"{"type":"permission.asked","data":{"id":"p-question","sessionID":"s1","action":"question","resources":["*"]}}"#,
                    )
                }
            }),
        )
        .route(
            "/api/session/s1/permission/p-question/reply",
            post({
                let attempts = attempts.clone();
                move |Json(_body): Json<Value>| {
                    let attempts = attempts.clone();
                    async move {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        (
                            status,
                            "provider body: private question title",
                        )
                    }
                }
            }),
        )
        .route("/api/session/s1/interrupt", interrupt_route(interrupts.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(move |event| {
                let _ = event_tx.send(event);
            }),
            approval_broker: None,
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");
    session
        .deliver(BatchId(9), Arc::from("hello"))
        .await
        .expect("prompt accepted");

    let (turn, accepted, error) = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(event) = event_rx.recv().await {
            if let AgentEvent::TurnFailed {
                turn,
                accepted,
                error,
            } = event
            {
                return (turn, accepted, error);
            }
        }
        panic!("event channel closed without a turn failure");
    })
    .await
    .expect("a failed rejection ends the turn instead of leaving it pending");

    assert_eq!(turn, BatchId(9));
    assert!(
        accepted,
        "the prompt was accepted before the request arrived"
    );
    assert!(
        error
            .message
            .contains("deny question permission p-question"),
        "the failure should name the request: {:?}",
        error.message
    );
    assert!(
        !error.message.contains("private question title"),
        "provider response bodies must not reach the turn failure: {:?}",
        error.message
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "a rejection is retried a bounded number of times before failing the turn"
    );
    expect_retired(&mut event_rx, &interrupts).await;
    session.close().await;
}

/// Records the order of approval cancellation and the interrupt request.
struct OrderBroker {
    log: Arc<std::sync::Mutex<Vec<&'static str>>>,
}

impl ApprovalBroker for OrderBroker {
    fn request_decision(
        &self,
        _request: ApprovalRequest,
    ) -> BoxFuture<'_, Result<ApprovalDecision, ApprovalBrokerError>> {
        Box::pin(futures::future::pending())
    }

    fn record_outcome(
        &self,
        _outcome: ApprovalOutcome,
    ) -> BoxFuture<'_, Result<(), ApprovalBrokerError>> {
        Box::pin(async { Ok(()) })
    }

    fn cancel_pending_for(
        &self,
        _scope: chaos_core::approval::ApprovalScope,
        _resolution: chaos_core::approval::ApprovalResolution,
    ) -> BoxFuture<'_, Result<(), ApprovalBrokerError>> {
        self.log.lock().unwrap().push("cancel");
        Box::pin(async { Ok(()) })
    }
}

/// Retiring a session fails its pending approvals closed before waiting on
/// the interrupt, so none can still be answered while that request is out
/// (STRM-855).
#[tokio::test]
async fn v2_retired_session_cancels_approvals_before_the_interrupt() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let prompted = Arc::new(tokio::sync::Notify::new());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/session/s1/prompt",
            post({
                let prompted = prompted.clone();
                move || {
                    let prompted = prompted.clone();
                    async move {
                        prompted.notify_one();
                        Json(serde_json::json!({ "data": {} }))
                    }
                }
            }),
        )
        .route(
            "/api/event",
            get({
                let prompted = prompted.clone();
                move || {
                    question_sse(
                        prompted.clone(),
                        r#"{"type":"form.created","data":{"form":{"id":"frm_1","sessionID":"s1","title":"Questions","fields":[]}}}"#,
                    )
                }
            }),
        )
        .route(
            "/api/session/s1/form/frm_1",
            delete(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "no") }),
        )
        .route(
            "/api/session/s1/interrupt",
            post({
                let log = log.clone();
                move || {
                    let log = log.clone();
                    async move {
                        log.lock().unwrap().push("interrupt");
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        Json(serde_json::json!({ "data": { "interrupted": true } }))
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(move |event| {
                let _ = event_tx.send(event);
            }),
            approval_broker: Some(Arc::new(OrderBroker { log: log.clone() })),
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");
    session
        .deliver(BatchId(9), Arc::from("hello"))
        .await
        .expect("prompt accepted");
    let interrupts = std::sync::atomic::AtomicUsize::new(1);
    expect_retired(&mut event_rx, &interrupts).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while log.lock().unwrap().len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "retirement cancels approvals and interrupts, got {:?}",
            log.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        log.lock().unwrap()[..2],
        ["cancel", "interrupt"],
        "pending approvals fail closed before the interrupt is awaited"
    );
    session.close().await;
}

/// A retired session takes no further prompts: one sent to it fails
/// unaccepted without reaching the server, so it can't be folded into the
/// execution stuck on the unanswered question (STRM-855).
#[tokio::test]
async fn v2_retired_session_refuses_new_prompts() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let prompts = Arc::new(AtomicUsize::new(0));
    let prompted = Arc::new(tokio::sync::Notify::new());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/session/s1/prompt",
            post({
                let prompted = prompted.clone();
                let prompts = prompts.clone();
                move || {
                    let prompted = prompted.clone();
                    let prompts = prompts.clone();
                    async move {
                        prompts.fetch_add(1, Ordering::SeqCst);
                        prompted.notify_one();
                        Json(serde_json::json!({ "data": {} }))
                    }
                }
            }),
        )
        .route(
            "/api/event",
            get({
                let prompted = prompted.clone();
                move || {
                    question_sse(
                        prompted.clone(),
                        r#"{"type":"form.created","data":{"form":{"id":"frm_1","sessionID":"s1","title":"Questions","fields":[]}}}"#,
                    )
                }
            }),
        )
        .route(
            "/api/session/s1/form/frm_1",
            delete(|| async { (StatusCode::INTERNAL_SERVER_ERROR, "no") }),
        )
        .route(
            "/api/session/s1/interrupt",
            interrupt_route(Arc::new(AtomicUsize::new(0))),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(move |event| {
                let _ = event_tx.send(event);
            }),
            approval_broker: None,
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");
    session
        .deliver(BatchId(9), Arc::from("hello"))
        .await
        .expect("prompt accepted");
    expect_retired(&mut event_rx, &AtomicUsize::new(1)).await;

    let refused = session.deliver(BatchId(10), Arc::from("next")).await;
    assert!(
        refused.is_err(),
        "a retired session refuses the next prompt"
    );
    let failed = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(event) = event_rx.recv().await {
            if let AgentEvent::TurnFailed { turn, accepted, .. } = event {
                return (turn, accepted);
            }
        }
        panic!("event channel closed without a turn failure");
    })
    .await
    .expect("the refused prompt fails its turn");
    assert_eq!(failed, (BatchId(10), false), "unaccepted, so it is retried");
    assert_eq!(
        prompts.load(Ordering::SeqCst),
        1,
        "the refused prompt never reaches the server"
    );
    session.close().await;
}

/// Our own chat MCP tools never prompt the user (Hx #2209): an `mcp`
/// permission ask naming the `chaos-control-…` entry and a known chat tool
/// is answered `once` directly, with no approval request to the broker and
/// no recorded outcome. The decision sender is never answered, so a broker
/// round-trip would time out waiting for the provider reply.
#[tokio::test]
async fn v2_chat_mcp_permission_is_auto_allowed_without_a_broker_card() {
    let (request_tx, mut request_rx) = mpsc::unbounded_channel();
    let (_choice_tx, choice_rx) = oneshot::channel::<ApprovalDecisionKind>();
    let (outcome_tx, mut outcome_rx) = mpsc::unbounded_channel();
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/api/session",
            post(|| async { Json(serde_json::json!({"data":{"id":"s1"}})) }),
        )
        .route(
            "/api/event",
            get(|| async {
                let body = concat!(
                    "data: {\"type\":\"permission.asked\",\"data\":",
                    "{\"id\":\"p1\",\"sessionID\":\"s1\",\"action\":\"mcp\",",
                    "\"resources\":[\"chaos-control-1a2b-3.chat_send\"],",
                    "\"source\":{\"type\":\"tool\",\"messageID\":\"m1\",\"id\":\"tool-1\"}}}\n\n"
                );
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    body,
                )
            }),
        )
        .route(
            "/api/session/s1/permission/p1/reply",
            post({
                let reply_tx = reply_tx.clone();
                move |Json(body): Json<Value>| {
                    let reply_tx = reply_tx.clone();
                    async move {
                        let _ = reply_tx.send(body);
                        StatusCode::NO_CONTENT
                    }
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let broker = Arc::new(TestApprovalBroker {
        requests: request_tx,
        decision: std::sync::Mutex::new(Some(choice_rx)),
        outcomes: outcome_tx,
    });
    let adapter = OpenCodeV2Adapter::new(OpenCodeV2Config {
        command: "opencode".into(),
        args: Vec::new(),
        env: Vec::new(),
        server_url: Some(format!("http://{addr}")),
        server_password: None,
        model: None,
    });
    let session = adapter
        .open(OpenSession {
            agent: MemberId(7),
            channel: ChannelId(4),
            handle: "tester".into(),
            cwd: std::env::temp_dir(),
            chat_tools: ChatToolsEndpoint {
                url: String::new(),
                token: String::new(),
                bridge: None,
            },
            events: EventSink::new(|_| {}),
            approval_broker: Some(broker),
            protected_paths: Default::default(),
            project: None,
        })
        .await
        .expect("open session");

    let reply = tokio::time::timeout(Duration::from_secs(2), reply_rx.recv())
        .await
        .expect("provider reply arrives without a broker decision")
        .expect("reply channel open");
    assert_eq!(reply["decision"], "once");
    assert!(
        request_rx.try_recv().is_err(),
        "a chat MCP ask must not reach the approval broker"
    );
    assert!(
        outcome_rx.try_recv().is_err(),
        "an auto-allowed chat MCP ask records no broker outcome"
    );
    session.close().await;
}
