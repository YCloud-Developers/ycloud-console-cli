use std::{
    path::Path,
    process::{Command, Output, Stdio},
    time::Duration,
};

use clap::Parser;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use wiremock::{
    matchers::{body_json, header, method, path},
    Mock, MockServer, ResponseTemplate,
};
use ycloud_console_cli::{
    cli::{Cli, Command as CliCommand, InboxCommand, InboxConversationsCommand},
    config::{AuthConfig, Config, DashboardConfig, OAuthSession},
    export::export_conversations,
    http::{DashboardApiError, DashboardClient, ExportTask, InvocationMode},
};

const CONVERSATION_EXPORT_PATH: &str = "/api/cli/v1/inbox/conversation-exports";
const CHECK_OPTIONS_HINT: &str =
    "check the other options first (columns, format, file name, timezone, export size)";
const CHANNEL_HINT: &str =
    "the server may not support --channel yet; omit --channel to export WhatsApp only";

fn task(status: &str) -> serde_json::Value {
    serde_json::json!({
        "taskId": "task-1",
        "taskType": "COMBINED",
        "status": status,
        "progress": 0,
        "recordCount": 2,
        "artifacts": [],
        "warnings": []
    })
}

#[tokio::test]
async fn create_export_sends_idempotency_key_and_is_never_retried() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/cli/v1/inbox/conversation-exports"))
        .and(header("authorization", "Bearer YCLI.access"))
        .and(header("idempotency-key", "export-key-1"))
        .and(body_json(serde_json::json!({
            "filter": {"inboxIds": ["inbox-1"]},
            "includeContacts": true
        })))
        .respond_with(ResponseTemplate::new(503).set_body_json(serde_json::json!({
            "code": 503,
            "msg": "unavailable",
            "error": {"code": "downstream_unavailable", "message": "retry later", "retryable": true},
            "requestId": "req-1",
            "traceId": "trace-1"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = DashboardClient::new_with_mode(server.uri(), InvocationMode::Automation).unwrap();
    let error = client
        .create_conversation_export(
            "YCLI.access",
            "export-key-1",
            &serde_json::json!({
                "filter": {"inboxIds": ["inbox-1"]},
                "includeContacts": true
            }),
        )
        .await
        .expect_err("async create must not retry a 503");
    assert!(error.to_string().contains("downstream_unavailable"));
}

#[tokio::test]
async fn query_understands_partial_success_and_ready_artifacts() {
    let server = MockServer::start().await;
    let mut data = task("PARTIAL_SUCCESS");
    data["progress"] = serde_json::json!(100);
    data["truncated"] = serde_json::json!(true);
    data["truncationReason"] = serde_json::json!("export_limit_reached");
    data["messageCompleteness"] = serde_json::json!("PARTIAL");
    data["artifacts"] = serde_json::json!([
        {"type": "CONVERSATIONS", "format": "CSV", "fileName": "conversations.csv", "status": "READY", "recordCount": 2},
        {"type": "CONTACTS", "format": "CSV", "fileName": "contacts.csv", "status": "FAILED", "recordCount": 0},
        {"type": "MANIFEST", "format": "JSON", "fileName": "manifest.json", "status": "READY"}
    ]);
    data["warnings"] = serde_json::json!(["contact artifact failed"]);
    Mock::given(method("POST"))
        .and(path("/api/cli/v1/exports/query"))
        .and(body_json(serde_json::json!({"taskId": "task-1"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 0,
            "data": data
        })))
        .mount(&server)
        .await;

    let client = DashboardClient::new(server.uri()).unwrap();
    let value: ExportTask = client
        .query_export("YCLI.access", "task-1")
        .await
        .unwrap()
        .require_data("query")
        .unwrap();
    assert!(value.terminal());
    assert_eq!(value.status, "PARTIAL_SUCCESS");
    assert_eq!(value.message_completeness.as_deref(), Some("PARTIAL"));
    assert_eq!(
        serde_json::to_value(&value).unwrap()["messageCompleteness"],
        "PARTIAL"
    );
    assert_eq!(value.truncated, Some(true));
    assert_eq!(
        value.truncation_reason.as_deref(),
        Some("export_limit_reached")
    );
    assert_eq!(
        value
            .artifacts
            .iter()
            .filter(|item| item.status == "READY")
            .count(),
        2
    );
}

#[tokio::test]
async fn signed_artifact_download_streams_and_returns_checksum() {
    let server = MockServer::start().await;
    let content = b"contactId,nickName\n1,Alice\n";
    Mock::given(method("GET"))
        .and(path("/signed/contacts.csv"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(content))
        .mount(&server)
        .await;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("contacts.csv.part");
    let client = DashboardClient::new_with_timeout(server.uri(), Duration::from_secs(2)).unwrap();
    let receipt = client
        .download_to_file(&format!("{}/signed/contacts.csv", server.uri()), &path)
        .await
        .unwrap();

    assert_eq!(std::fs::read(&path).unwrap(), content);
    assert_eq!(receipt.size, content.len() as u64);
    assert_eq!(
        receipt.checksum_sha256,
        format!("{:x}", Sha256::digest(content))
    );
}

#[tokio::test]
async fn message_part_url_request_uses_stable_artifact_identity() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/cli/v1/exports/artifact-url"))
        .and(body_json(serde_json::json!({
            "taskId": "task-1",
            "artifactType": "MESSAGES",
            "artifactId": "messages-00002",
            "partNumber": 2
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 0,
            "data": {
                "taskId": "task-1",
                "artifactId": "messages-00002",
                "artifactType": "MESSAGES",
                "partNumber": 2,
                "fileName": "messages-00002.jsonl",
                "url": "https://example.invalid/messages-00002.jsonl",
                "expiresAt": 1000
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = DashboardClient::new(server.uri()).unwrap();
    let value = client
        .export_artifact_url(
            "YCLI.access",
            "task-1",
            "MESSAGES",
            Some("messages-00002"),
            Some(2),
        )
        .await
        .unwrap()
        .require_data("artifact URL")
        .unwrap();

    assert_eq!(value.artifact_id.as_deref(), Some("messages-00002"));
    assert_eq!(value.part_number, Some(2));
}

fn profile(server: &MockServer, location: &Path) {
    let origin = server.uri();
    Config {
        dashboard: DashboardConfig {
            base_url: origin.clone(),
        },
        auth: AuthConfig {
            oauth: Some(OAuthSession {
                version: 2,
                business_base_url: Some(origin.clone()),
                token_endpoint: Some(format!("{origin}/api/oauth/v1/token")),
                revocation_endpoint: Some(format!("{origin}/api/oauth/v1/revoke")),
                refresh_uncertain: false,
                issuer: origin.clone(),
                client_id: "ycloud-console-cli".into(),
                resource: format!("{origin}/api/cli"),
                access_expires_at: 4_102_444_800,
            }),
            token_type: "Bearer".into(),
            access_token: "fixture-access".into(),
            refresh_token: "fixture-refresh".into(),
            record_id: "fixture-record".into(),
            requested_permissions: vec!["yc.inbox.conversation.export".into()],
            tenant_id: None,
            user_id: None,
        },
    }
    .save(location)
    .unwrap();
}

async fn run_export(server: &MockServer, arguments: &[&str]) -> Output {
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    profile(server, &config);
    let arguments: Vec<String> = arguments.iter().map(|value| value.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let output = Command::new(env!("CARGO_BIN_EXE_ycloud"))
            .env("YCLOUD_OAUTH_TEST_LOOPBACK", "1")
            .arg("--config")
            .arg(config)
            .args(["inbox", "conversations", "export", "--no-wait"])
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        drop(directory);
        output
    })
    .await
    .unwrap()
}

fn stderr(output: &Output) -> String {
    let stderr = String::from_utf8(output.stderr.clone()).unwrap();
    assert!(!stderr.contains("fixture-access"), "{stderr}");
    assert!(!stderr.contains("fixture-refresh"), "{stderr}");
    stderr
}

/// Runs the export against a server that accepts it and returns the only request body sent.
async fn accepted_body(arguments: &[&str]) -> Value {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CONVERSATION_EXPORT_PATH))
        .and(header("authorization", "Bearer fixture-access"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"code": 0, "data": task("PENDING")})),
        )
        .mount(&server)
        .await;
    let output = run_export(&server, arguments).await;
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    requests[0].body_json().unwrap()
}

async fn rejecting_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CONVERSATION_EXPORT_PATH))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "code": 400,
            "msg": "CLI request could not be completed",
            "error": {
                "code": "validation_failed",
                "message": "CLI request could not be completed",
                "retryable": false
            },
            "requestId": "req-old",
            "traceId": "trace-old"
        })))
        .mount(&server)
        .await;
    server
}

/// The request body sent by CLI 0.7.0, before channel selection existed.
fn default_body() -> Value {
    json!({
        "filter": {"statusScope": "ALL"},
        "columns": [],
        "format": "AUTO",
        "includeContacts": true,
        "includeMessages": true,
        "archive": false,
        "timezone": "GMT",
        "fileName": null
    })
}

#[tokio::test]
async fn export_without_channel_sends_the_unchanged_request() {
    assert_eq!(accepted_body(&[]).await, default_body());

    let mut with_inbox = default_body();
    with_inbox["filter"]["inboxIds"] = json!(["inbox-1"]);
    assert_eq!(accepted_body(&["--inbox-id", "inbox-1"]).await, with_inbox);
}

#[tokio::test]
async fn export_sends_selected_channels_once_each_at_the_top_level() {
    for (arguments, channels) in [
        (vec!["--channel", "WHATSAPP"], json!(["WHATSAPP"])),
        (
            vec!["--channel", "WHATSAPP,MESSENGER,INSTAGRAM"],
            json!(["WHATSAPP", "MESSENGER", "INSTAGRAM"]),
        ),
        (
            vec!["--channel", "INSTAGRAM", "--channel", "MESSENGER"],
            json!(["INSTAGRAM", "MESSENGER"]),
        ),
        (
            vec!["--channel", "MESSENGER,MESSENGER", "--channel", "MESSENGER"],
            json!(["MESSENGER"]),
        ),
    ] {
        let mut expected = default_body();
        expected["channels"] = channels;
        assert_eq!(accepted_body(&arguments).await, expected, "{arguments:?}");
    }
}

#[tokio::test]
async fn export_accepts_inbox_id_with_whatsapp_only() {
    let mut expected = default_body();
    expected["filter"]["inboxIds"] = json!(["inbox-1"]);
    expected["channels"] = json!(["WHATSAPP"]);
    assert_eq!(
        accepted_body(&["--inbox-id", "inbox-1", "--channel", "WHATSAPP"]).await,
        expected
    );
}

#[tokio::test]
async fn invalid_channels_fail_locally_and_list_the_accepted_values() {
    let server = MockServer::start().await;
    for arguments in [
        vec!["--channel", "whatsapp"],
        vec!["--channel", "Messenger"],
        vec!["--channel", "TELEGRAM"],
        vec!["--channel", "WHATSAPP,telegram"],
        vec!["--channel", ""],
        vec!["--channel="],
        vec!["--channel", "WHATSAPP,"],
        vec!["--channel"],
    ] {
        let output = run_export(&server, &arguments).await;
        let stderr = stderr(&output);
        assert!(!output.status.success(), "{arguments:?}");
        for value in ["--channel", "WHATSAPP, MESSENGER, INSTAGRAM"] {
            assert!(stderr.contains(value), "{arguments:?}: {stderr}");
        }
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn inbox_id_with_messenger_or_instagram_fails_before_any_request() {
    let server = MockServer::start().await;
    for channels in ["MESSENGER", "INSTAGRAM", "WHATSAPP,MESSENGER"] {
        let output = run_export(&server, &["--inbox-id", "inbox-1", "--channel", channels]).await;
        let stderr = stderr(&output);
        assert!(!output.status.success(), "{channels}");
        assert!(
            stderr.contains("--inbox-id") && stderr.contains("WHATSAPP"),
            "{channels}: {stderr}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn older_server_rejection_keeps_the_original_error_and_adds_a_hint() {
    let server = rejecting_server().await;
    let output = run_export(&server, &["--channel", "MESSENGER"]).await;
    let message = stderr(&output);
    assert!(!output.status.success());
    for expected in [
        CHECK_OPTIONS_HINT,
        CHANNEL_HINT,
        "HTTP 400",
        "validation_failed: CLI request could not be completed",
        "req-old",
    ] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(message.find(CHECK_OPTIONS_HINT) < message.find(CHANNEL_HINT));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    let server = rejecting_server().await;
    let output = run_export(&server, &[]).await;
    let message = stderr(&output);
    assert!(!output.status.success());
    assert!(message.contains("validation_failed"), "{message}");
    assert!(!message.contains(CHECK_OPTIONS_HINT), "{message}");
    assert!(!message.contains(CHANNEL_HINT), "{message}");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn unrelated_server_errors_do_not_get_the_channel_hint() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CONVERSATION_EXPORT_PATH))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({
            "code": 503,
            "error": {"code": "downstream_unavailable", "message": "retry later", "retryable": true}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let output = run_export(&server, &["--channel", "MESSENGER"]).await;
    let message = stderr(&output);
    assert!(!output.status.success());
    assert!(message.contains("downstream_unavailable"), "{message}");
    assert!(!message.contains(CHANNEL_HINT), "{message}");
}

#[tokio::test]
async fn channel_hint_preserves_the_typed_api_error() {
    let server = rejecting_server().await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    profile(&server, &config);
    let cli = Cli::try_parse_from([
        "ycloud",
        "inbox",
        "conversations",
        "export",
        "--no-wait",
        "--channel",
        "MESSENGER",
    ])
    .unwrap();
    let CliCommand::Inbox {
        command:
            InboxCommand::Conversations {
                command: InboxConversationsCommand::Export(args),
            },
    } = cli.command
    else {
        panic!("expected conversation export");
    };

    let client = DashboardClient::new(server.uri()).unwrap();
    let error = export_conversations(&client, &config, args)
        .await
        .unwrap_err();

    assert!(error.to_string().contains(CHANNEL_HINT));
    let api = error.downcast_ref::<DashboardApiError>().unwrap();
    assert_eq!(api.code(), "validation_failed");
    assert_eq!(api.request_id(), Some("req-old"));
}

#[test]
fn channel_is_only_available_on_conversation_export() {
    let help = |command: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_ycloud"))
            .args(["inbox", "conversations", command, "--help"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let export = help("export");
    assert!(
        export.contains("--channel WHATSAPP,MESSENGER,INSTAGRAM"),
        "{export}"
    );
    assert!(!help("search").contains("--channel"));
    assert!(Cli::try_parse_from([
        "ycloud",
        "inbox",
        "conversations",
        "search",
        "--channel",
        "WHATSAPP",
    ])
    .is_err());
}
