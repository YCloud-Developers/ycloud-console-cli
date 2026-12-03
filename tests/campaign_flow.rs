use std::{
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::{json, Value};
use wiremock::{
    matchers::{body_json, header, method, path},
    Mock, MockServer, ResponseTemplate,
};
use ycloud_console_cli::{
    campaign::{
        CampaignAnalyticsRequest, CampaignMessageExportRequest, CampaignMessageSearchRequest,
    },
    config::{AuthConfig, Config, DashboardConfig, OAuthSession},
    http::DashboardClient,
};

const SUMMARY_PATH: &str = "/api/cli/v1/campaigns/analytics-summary";

#[tokio::test]
async fn multi_campaign_message_search_uses_stable_cursor_contract() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/cli/v1/campaigns/messages/search"))
        .and(header("authorization", "Bearer YCLI.access"))
        .and(body_json(serde_json::json!({
            "campaignIds": ["campaign-1", "campaign-2"],
            "startTime": 1,
            "endTime": 2,
            "timezone": "UTC",
            "statuses": ["delivered"],
            "limit": 100,
            "cursor": "cursor-1"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 0,
            "data": [{
                "messageId": "message-1",
                "campaignId": "campaign-1",
                "recipient": "861****8000",
                "status": "delivered"
            }],
            "pagination": {"nextCursor": "cursor-2", "hasMore": true},
            "warnings": []
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = DashboardClient::new(server.uri()).unwrap();
    let response = client
        .campaign_messages_search(
            "YCLI.access",
            &CampaignMessageSearchRequest {
                campaign_ids: vec!["campaign-1".into(), "campaign-2".into()],
                start_time: 1,
                end_time: 2,
                timezone: "UTC".into(),
                statuses: vec!["delivered".into()],
                template_names: Vec::new(),
                business_phones: Vec::new(),
                limit: 100,
                cursor: Some("cursor-1".into()),
            },
        )
        .await
        .unwrap();

    assert_eq!(response.data.unwrap()[0].message_id, "message-1");
    assert_eq!(
        response.pagination.unwrap().next_cursor.as_deref(),
        Some("cursor-2")
    );
}

#[tokio::test]
async fn campaign_analytics_preserves_unavailable_source() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/cli/v1/campaigns/analytics"))
        .and(body_json(serde_json::json!({
            "campaignIds": ["campaign-1"],
            "startTime": 1,
            "endTime": 2,
            "timezone": "UTC",
            "dimensions": ["campaign"]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "code": 0,
            "data": {
                "windowStart": 1,
                "windowEnd": 2,
                "timezone": "UTC",
                "dataPoints": [{"campaignId": "campaign-1", "total": 2}],
                "campaignLifetimeMetrics": [{
                    "campaignId": "campaign-1",
                    "clicked": 7,
                    "scope": "CAMPAIGN_LIFETIME"
                }],
                "availability": [
                    {"source": "security", "available": true, "freshThrough": 2},
                    {
                        "source": "clicks",
                        "available": false,
                        "scope": "CAMPAIGN_LIFETIME",
                        "reasonCode": "source_unavailable"
                    }
                ]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = DashboardClient::new(server.uri()).unwrap();
    let data = client
        .campaign_analytics(
            "YCLI.access",
            &CampaignAnalyticsRequest {
                campaign_ids: vec!["campaign-1".into()],
                start_time: 1,
                end_time: 2,
                timezone: "UTC".into(),
                dimensions: vec!["campaign".into()],
            },
        )
        .await
        .unwrap()
        .require_data("Campaign analytics")
        .unwrap();

    assert!(!data.availability[1].available);
    assert_eq!(data.campaign_lifetime_metrics.len(), 1);
    assert_eq!(data.campaign_lifetime_metrics[0].campaign_id, "campaign-1");
    assert_eq!(data.campaign_lifetime_metrics[0].clicked, 7);
    assert_eq!(data.campaign_lifetime_metrics[0].scope, "CAMPAIGN_LIFETIME");
    assert_eq!(
        data.availability[1].scope.as_deref(),
        Some("CAMPAIGN_LIFETIME")
    );
    assert_eq!(
        data.availability[1].reason_code.as_deref(),
        Some("source_unavailable")
    );
}

#[tokio::test]
async fn campaign_export_uses_dedicated_stable_path() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/cli/v1/campaign-message-exports"))
        .and(header("idempotency-key", "campaign-export-1"))
        .and(body_json(serde_json::json!({
            "campaignIds": ["campaign-1"],
            "startTime": 1,
            "endTime": 2,
            "timezone": "UTC"
        })))
        .respond_with(ResponseTemplate::new(202).set_body_json(task("PENDING")))
        .expect(1)
        .mount(&server)
        .await;

    let client = DashboardClient::new(server.uri()).unwrap();
    let created = client
        .create_campaign_message_export(
            "YCLI.access",
            "campaign-export-1",
            &CampaignMessageExportRequest {
                campaign_ids: vec!["campaign-1".into()],
                start_time: 1,
                end_time: 2,
                timezone: "UTC".into(),
                statuses: Vec::new(),
                template_names: Vec::new(),
                business_phones: Vec::new(),
                file_name: None,
            },
        )
        .await
        .unwrap()
        .require_data("Campaign export")
        .unwrap();
    assert_eq!(created.task_type, "CAMPAIGN_MESSAGE");
    assert_eq!(created.status, "PENDING");
}

fn task(status: &str) -> serde_json::Value {
    serde_json::json!({
        "code": 0,
        "data": {
            "taskId": "task-1",
            "taskType": "CAMPAIGN_MESSAGE",
            "status": status,
            "progress": 0,
            "artifacts": [],
            "warnings": []
        }
    })
}

fn save_profile(server: &MockServer, location: &Path) {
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
            requested_permissions: vec![
                "yc.campaign.record.read".into(),
                "yc.whatsapp.analytics.read".into(),
            ],
            tenant_id: None,
            user_id: None,
        },
    }
    .save(location)
    .unwrap();
}

async fn run_cli(config: &Path, arguments: &[&str]) -> Output {
    let config = config.to_owned();
    let arguments: Vec<String> = arguments.iter().map(|value| value.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_ycloud"))
            .env("YCLOUD_OAUTH_TEST_LOOPBACK", "1")
            .arg("--config")
            .arg(config)
            .args(arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn campaign(id: &str, name: &str) -> Value {
    json!({
        "campaignId": id,
        "name": name,
        "status": 2,
        "createTime": 1782921600000_i64,
        "sendTime": 1782925200000_i64,
        "endTime": 1782928800000_i64,
        "wabaId": "waba-fixture",
        "businessPhone": "+10000000000",
        "templateName": "spring_sale",
        "templateLanguage": "en"
    })
}

fn ok_summary(metrics: Value) -> Value {
    json!({
        "outcome": "OK",
        "reasonCode": null,
        "cost": {"amount": "12.3456", "currency": "USD"},
        "goal": {
            "status": "available",
            "reasonCode": null,
            "label": "Order paid (Customers have to match within 3 days)",
            "definition": {
                "type": "event",
                "eventName": "order_paid",
                "attributeKey": null,
                "operator": null,
                "expectedValue": null,
                "attributionWindowMinutes": 4320
            },
            "completeCount": 5,
            "metrics": metrics
        }
    })
}

fn unavailable_summary() -> Value {
    json!({
        "outcome": "UNAVAILABLE",
        "reasonCode": "campaign_not_completed",
        "cost": null,
        "goal": null
    })
}

fn failed_summary() -> Value {
    json!({
        "outcome": "FAILED",
        "reasonCode": "summary_source_unavailable",
        "cost": null,
        "goal": null
    })
}

fn record(campaign: Value, lifetime_summary: Value) -> Value {
    json!({"campaign": campaign, "lifetimeSummary": lifetime_summary})
}

fn summary_page(
    counts: [u64; 4],
    records: Vec<Value>,
    has_more: bool,
    next_cursor: Option<&str>,
) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "code": 0,
        "data": {
            "summary": {
                "matched": counts[0],
                "succeeded": counts[1],
                "unavailable": counts[2],
                "failed": counts[3]
            },
            "records": records,
            "hasMore": has_more,
            "nextCursor": next_cursor
        }
    }))
}

async fn mount_summary(server: &MockServer, body: Value, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(SUMMARY_PATH))
        .and(header("authorization", "Bearer fixture-access"))
        .and(body_json(body))
        .respond_with(response)
        .expect(1)
        .mount(server)
        .await;
}

fn batch_body(cursor: Option<&str>) -> Value {
    let mut body = json!({
        "startTime": 1782921600000_i64,
        "endTime": 1783526400000_i64,
        "timezone": "Asia/Shanghai"
    });
    if let Some(cursor) = cursor {
        body["cursor"] = json!(cursor);
    }
    body
}

const BATCH_ARGS: [&str; 8] = [
    "campaign",
    "analytics-summary",
    "--start-time",
    "1782921600000",
    "--end-time",
    "1783526400000",
    "--timezone",
    "Asia/Shanghai",
];

fn directory_entries(directory: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[tokio::test]
async fn analytics_summary_single_campaign_prints_merged_json() {
    let server = MockServer::start().await;
    let item = record(
        campaign("campaign-1", "Spring sale"),
        ok_summary(json!([{"key": "total_price", "label": "Total price", "value": "99.50"}])),
    );
    mount_summary(
        &server,
        json!({"campaignId": "campaign-1", "timezone": "UTC"}),
        summary_page([1, 1, 0, 0], vec![item.clone()], false, None),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    save_profile(&server, &config);

    let output = run_cli(
        &config,
        &[
            "campaign",
            "analytics-summary",
            "--campaign-id",
            "campaign-1",
        ],
    )
    .await;

    assert!(output.status.success(), "{}", stderr(&output));
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(
        value,
        json!({
            "summary": {"matched": 1, "succeeded": 1, "unavailable": 0, "failed": 0},
            "records": [item]
        })
    );
}

#[tokio::test]
async fn analytics_summary_batch_follows_cursor_and_merges_pages_into_output_file() {
    let server = MockServer::start().await;
    let first = record(campaign("campaign-3", "Third"), ok_summary(json!([])));
    let second = record(campaign("campaign-2", "Second"), unavailable_summary());
    let third = record(
        campaign("campaign-1", "First"),
        ok_summary(json!([{"key": "total_price", "label": "Total price", "value": "10"}])),
    );
    mount_summary(
        &server,
        batch_body(None),
        summary_page([1, 1, 0, 0], vec![first.clone()], true, Some("cursor-2")),
    )
    .await;
    mount_summary(
        &server,
        batch_body(Some("cursor-2")),
        summary_page([1, 0, 1, 0], vec![second.clone()], true, Some("cursor-3")),
    )
    .await;
    mount_summary(
        &server,
        batch_body(Some("cursor-3")),
        summary_page([1, 1, 0, 0], vec![third.clone()], false, None),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    save_profile(&server, &config);
    let exports = tempfile::tempdir().unwrap();
    let target = exports.path().join("summary.json");

    let mut arguments = BATCH_ARGS.to_vec();
    let target_arg = target.to_str().unwrap();
    arguments.extend(["--output", target_arg]);
    let output = run_cli(&config, &arguments).await;

    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).is_empty());
    let value: Value = serde_json::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
    assert_eq!(
        value,
        json!({
            "summary": {"matched": 3, "succeeded": 2, "unavailable": 1, "failed": 0},
            "records": [first, second, third]
        })
    );
    assert!(value.get("hasMore").is_none());
    assert!(value.get("nextCursor").is_none());
    assert_eq!(directory_entries(exports.path()), ["summary.json"]);
}

#[tokio::test]
async fn analytics_summary_page_failure_writes_nothing_and_exits_with_error() {
    let server = MockServer::start().await;
    mount_summary(
        &server,
        batch_body(None),
        summary_page(
            [1, 1, 0, 0],
            vec![record(
                campaign("campaign-3", "Third"),
                ok_summary(json!([])),
            )],
            true,
            Some("cursor-2"),
        ),
    )
    .await;
    mount_summary(
        &server,
        batch_body(Some("cursor-2")),
        ResponseTemplate::new(503).set_body_json(json!({
            "code": 503,
            "message": "Campaign search is unavailable",
            "data": null,
            "error": {
                "code": "downstream_unavailable",
                "message": "Campaign search is unavailable",
                "retryable": false,
                "details": {"reasonCode": "campaign_search_unavailable"}
            }
        })),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    save_profile(&server, &config);
    let exports = tempfile::tempdir().unwrap();
    let target = exports.path().join("summary.csv");

    let mut arguments = BATCH_ARGS.to_vec();
    let target_arg = target.to_str().unwrap();
    arguments.extend(["--format", "csv", "--output", target_arg]);
    let output = run_cli(&config, &arguments).await;

    assert!(!output.status.success());
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("page 2 failed"),
        "{}",
        stderr(&output)
    );
    assert!(!target.exists());
    assert!(directory_entries(exports.path()).is_empty());
}

#[tokio::test]
async fn analytics_summary_failed_record_prints_output_then_exits_with_error() {
    let server = MockServer::start().await;
    let records = vec![
        record(campaign("campaign-2", "Second"), failed_summary()),
        record(campaign("campaign-1", "First"), ok_summary(json!([]))),
    ];
    mount_summary(
        &server,
        batch_body(None),
        summary_page([2, 1, 0, 1], records.clone(), false, None),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    save_profile(&server, &config);

    let output = run_cli(&config, &BATCH_ARGS).await;

    assert!(!output.status.success());
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["records"], json!(records));
    assert!(
        stderr(&output).contains("matched=2, succeeded=1, unavailable=0, failed=1"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test]
async fn analytics_summary_unavailable_records_do_not_fail_the_command() {
    let server = MockServer::start().await;
    mount_summary(
        &server,
        batch_body(None),
        summary_page(
            [1, 0, 1, 0],
            vec![record(
                campaign("campaign-1", "Pending"),
                unavailable_summary(),
            )],
            false,
            None,
        ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    save_profile(&server, &config);

    let output = run_cli(&config, &BATCH_ARGS).await;

    assert!(output.status.success(), "{}", stderr(&output));
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(value["summary"]["unavailable"], 1);
    assert_eq!(
        value["records"][0]["lifetimeSummary"]["outcome"],
        "UNAVAILABLE"
    );
}

#[tokio::test]
async fn analytics_summary_csv_escapes_fields_and_adds_metric_columns_in_first_seen_order() {
    let server = MockServer::start().await;
    let mut tricky = campaign("campaign-1", "Sale, \"VIP\"\nwave");
    tricky["templateName"] = Value::Null;
    let records = vec![
        record(
            tricky,
            ok_summary(json!([
                {"key": "total_price", "label": "Total price", "value": "99.50"},
                {"key": "quantity", "label": "Quantity", "value": "3"}
            ])),
        ),
        record(
            campaign("campaign-2", "Plain"),
            ok_summary(json!([
                {"key": "discount", "label": "Discount", "value": "1.25"},
                {"key": "total_price", "label": "Total price", "value": "10"}
            ])),
        ),
        record(campaign("campaign-3", "Pending"), unavailable_summary()),
    ];
    mount_summary(
        &server,
        batch_body(None),
        summary_page([3, 2, 1, 0], records, false, None),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    save_profile(&server, &config);

    let mut arguments = BATCH_ARGS.to_vec();
    arguments.extend(["--format", "csv"]);
    let output = run_cli(&config, &arguments).await;

    assert!(output.status.success(), "{}", stderr(&output));
    let label = "Order paid (Customers have to match within 3 days)";
    let expected = [
        "campaign_id,name,status,create_time,send_time,end_time,waba_id,business_phone,template_name,template_language,outcome,reason_code,cost_amount,cost_currency,goal_status,goal_label,goal_complete_count,metric:total_price,metric:quantity,metric:discount".to_string(),
        format!("campaign-1,\"Sale, \"\"VIP\"\"\nwave\",2,1782921600000,1782925200000,1782928800000,waba-fixture,+10000000000,,en,OK,,12.3456,USD,available,{label},5,99.50,3,"),
        format!("campaign-2,Plain,2,1782921600000,1782925200000,1782928800000,waba-fixture,+10000000000,spring_sale,en,OK,,12.3456,USD,available,{label},5,10,,1.25"),
        "campaign-3,Pending,2,1782921600000,1782925200000,1782928800000,waba-fixture,+10000000000,spring_sale,en,UNAVAILABLE,campaign_not_completed,,,,,,,,".to_string(),
    ]
    .map(|line| format!("{line}\r\n"))
    .concat();
    assert_eq!(stdout(&output), expected);
}

#[tokio::test]
async fn analytics_summary_refuses_to_overwrite_an_existing_output_file() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    save_profile(&server, &config);
    let exports = tempfile::tempdir().unwrap();
    let target = exports.path().join("summary.json");
    std::fs::write(&target, "keep me").unwrap();

    let output = run_cli(
        &config,
        &[
            "campaign",
            "analytics-summary",
            "--campaign-id",
            "campaign-1",
            "--output",
            target.to_str().unwrap(),
        ],
    )
    .await;

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("already exists"),
        "{}",
        stderr(&output)
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
    assert_eq!(directory_entries(exports.path()), ["summary.json"]);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn campaign_analytics_passes_through_optional_lifetime_summary() {
    let server = MockServer::start().await;
    let lifetime_summary = ok_summary(json!([
        {"key": "total_price", "label": "Total price", "value": "99.50"}
    ]));
    Mock::given(method("POST"))
        .and(path("/api/cli/v1/campaigns/analytics"))
        .and(header("authorization", "Bearer fixture-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "code": 0,
            "data": {
                "windowStart": 1,
                "windowEnd": 2,
                "timezone": "UTC",
                "dataPoints": [],
                "campaignLifetimeMetrics": [
                    {
                        "campaignId": "campaign-1",
                        "clicked": 7,
                        "scope": "CAMPAIGN_LIFETIME",
                        "lifetimeSummary": lifetime_summary
                    },
                    {"campaignId": "campaign-2", "clicked": 0, "scope": "CAMPAIGN_LIFETIME"}
                ],
                "availability": []
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.toml");
    save_profile(&server, &config);

    let output = run_cli(
        &config,
        &[
            "campaign",
            "analytics",
            "--campaign-id",
            "campaign-1,campaign-2",
            "--start-time",
            "1",
            "--end-time",
            "2",
        ],
    )
    .await;

    assert!(output.status.success(), "{}", stderr(&output));
    let value: Value = serde_json::from_str(&stdout(&output)).unwrap();
    let metrics = &value["campaignLifetimeMetrics"];
    assert_eq!(metrics[0]["lifetimeSummary"], lifetime_summary);
    assert_eq!(metrics[0]["clicked"], 7);
    assert!(metrics[1].get("lifetimeSummary").is_none());
    assert_eq!(metrics[1]["campaignId"], "campaign-2");
}
