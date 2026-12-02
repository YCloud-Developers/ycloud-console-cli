use std::{
    collections::HashSet,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::{Days, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    cli::{
        CampaignAnalyticsArgs, CampaignAnalyticsSummaryArgs, CampaignExportArgs, CampaignListArgs,
        CampaignMessageFilterArgs, CampaignMessagesArgs, CampaignSummaryFormat,
    },
    config::Config,
    export,
    http::DashboardClient,
};

pub async fn list(
    client: &DashboardClient,
    config_path: &Path,
    args: CampaignListArgs,
) -> Result<()> {
    validate_optional_campaign_ids(&args.campaign_ids)?;
    let config = Config::load(config_path)?;
    let data = client
        .campaigns_search(
            &config.auth.access_token,
            &CampaignSearchRequest::from(args),
        )
        .await?
        .require_data("Campaign search")?;
    println!("{}", serde_json::to_string_pretty(&data)?);
    Ok(())
}

pub async fn messages(
    client: &DashboardClient,
    config_path: &Path,
    args: CampaignMessagesArgs,
) -> Result<()> {
    validate_filter(&args.filter)?;
    let config = Config::load(config_path)?;
    let response = client
        .campaign_messages_search(
            &config.auth.access_token,
            &CampaignMessageSearchRequest::from(args),
        )
        .await?;
    let pagination = response.pagination.as_ref().map(|value| {
        json!({
            "nextCursor": value.next_cursor,
            "hasMore": value.has_more,
            "total": value.total,
        })
    });
    let warnings = response
        .warnings
        .iter()
        .map(|value| json!({"code": value.code, "message": value.message}))
        .collect::<Vec<_>>();
    let data = response.require_data("Campaign message search")?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "data": data,
            "pagination": pagination,
            "warnings": warnings,
        }))?
    );
    Ok(())
}

pub async fn analytics(
    client: &DashboardClient,
    config_path: &Path,
    args: CampaignAnalyticsArgs,
) -> Result<()> {
    validate_campaign_ids(&args.campaign_ids)?;
    validate_window(args.start_time, args.end_time, &args.timezone)?;
    if args.dimensions.is_empty() || args.dimensions.len() > 6 {
        anyhow::bail!("Campaign analytics requires 1 to 6 dimensions");
    }
    let config = Config::load(config_path)?;
    let data = client
        .campaign_analytics(
            &config.auth.access_token,
            &CampaignAnalyticsRequest::from(args),
        )
        .await?
        .require_data("Campaign analytics")?;
    println!("{}", serde_json::to_string_pretty(&data)?);
    Ok(())
}

pub async fn analytics_summary(
    client: &DashboardClient,
    config_path: &Path,
    args: CampaignAnalyticsSummaryArgs,
) -> Result<()> {
    let request = CampaignAnalyticsSummaryRequest::try_from(&args)?;
    if let Some(output) = &args.output {
        ensure_output_absent(output)?;
    }
    let config = Config::load(config_path)?;
    let export = fetch_analytics_summary(client, &config.auth.access_token, request).await?;
    let rendered = match args.format {
        CampaignSummaryFormat::Json => {
            let mut text = serde_json::to_string_pretty(&export)?;
            text.push('\n');
            text
        }
        CampaignSummaryFormat::Csv => render_summary_csv(&export.records),
    };
    match &args.output {
        Some(output) => write_new_file(output, rendered.as_bytes())?,
        None => {
            let mut stdout = io::stdout().lock();
            stdout.write_all(rendered.as_bytes())?;
            stdout.flush()?;
        }
    }
    let failed = export
        .records
        .iter()
        .filter(|record| record.lifetime_summary.is_failed())
        .count();
    if failed > 0 {
        let summary = &export.summary;
        eprintln!(
            "Campaign analytics summary: matched={}, succeeded={}, unavailable={}, failed={}",
            summary.matched, summary.succeeded, summary.unavailable, summary.failed
        );
        anyhow::bail!(
            "{failed} Campaign lifetime summaries failed; see outcome and reasonCode in the output"
        );
    }
    Ok(())
}

async fn fetch_analytics_summary(
    client: &DashboardClient,
    access_token: &str,
    mut request: CampaignAnalyticsSummaryRequest,
) -> Result<CampaignAnalyticsSummaryExport> {
    let batch = request.campaign_id.is_none();
    let mut export = CampaignAnalyticsSummaryExport::default();
    let mut seen_cursors = HashSet::new();
    let mut page = 0usize;
    loop {
        page += 1;
        let data = match client
            .campaign_analytics_summary(access_token, &request)
            .await
            .and_then(|response| response.require_data("Campaign analytics summary"))
        {
            Ok(data) => data,
            Err(error) => return Err(report_page_failure(page, error)),
        };
        export.summary.add(&data.summary);
        export.records.extend(data.records);
        if !batch || !data.has_more {
            return Ok(export);
        }
        let cursor = match data.next_cursor.filter(|value| !value.is_empty()) {
            Some(cursor) if seen_cursors.insert(cursor.clone()) => cursor,
            Some(_) => {
                return Err(report_page_failure(
                    page,
                    anyhow::anyhow!("Campaign analytics summary returned a repeated nextCursor"),
                ))
            }
            None => {
                return Err(report_page_failure(
                    page,
                    anyhow::anyhow!(
                        "Campaign analytics summary returned hasMore without nextCursor"
                    ),
                ))
            }
        };
        request.cursor = Some(cursor);
    }
}

fn report_page_failure(page: usize, error: anyhow::Error) -> anyhow::Error {
    eprintln!("Campaign analytics summary request for page {page} failed; no output was written.");
    error
}

fn ensure_output_absent(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        return Err(output_exists(path));
    }
    Ok(())
}

fn write_new_file(path: &Path, contents: &[u8]) -> Result<()> {
    ensure_output_absent(path)?;
    let temporary = temporary_output_path(path)?;
    let result = (|| -> Result<()> {
        write_exclusive(&temporary, contents)
            .with_context(|| format!("failed to write temporary output {}", temporary.display()))?;
        publish_without_overwrite(&temporary, path, contents)
    })();
    let _ = fs::remove_file(&temporary);
    result
}

fn publish_without_overwrite(temporary: &Path, path: &Path, contents: &[u8]) -> Result<()> {
    // A hard link publishes the complete file and fails atomically when the target exists.
    match fs::hard_link(temporary, path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(output_exists(path)),
        // Filesystems without hard links: create the target itself with O_CREAT|O_EXCL so an
        // existing or concurrently created file is never replaced.
        Err(_) => match write_exclusive(path, contents) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(output_exists(path)),
            Err(error) => Err(anyhow::Error::new(error)
                .context(format!("failed to write output {}", path.display()))),
        },
    }
}

/// Creates `path` only if it does not exist and writes `contents`; removes the partially written
/// file it created when writing fails.
fn write_exclusive(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    let written = file.write_all(contents).and_then(|()| file.sync_all());
    if written.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    written
}

fn output_exists(path: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "output file already exists: {}; choose a new path",
        path.display()
    )
}

fn temporary_output_path(path: &Path) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .with_context(|| format!("output path must name a file: {}", path.display()))?;
    Ok(path.with_file_name(format!(".{file_name}.{:032x}.tmp", rand::random::<u128>())))
}

const SUMMARY_CSV_COLUMNS: [&str; 17] = [
    "campaign_id",
    "name",
    "status",
    "create_time",
    "send_time",
    "end_time",
    "waba_id",
    "business_phone",
    "template_name",
    "template_language",
    "outcome",
    "reason_code",
    "cost_amount",
    "cost_currency",
    "goal_status",
    "goal_label",
    "goal_complete_count",
];

pub fn render_summary_csv(records: &[CampaignSummaryRecord]) -> String {
    let mut metric_keys: Vec<&str> = Vec::new();
    let mut seen = HashSet::new();
    for record in records {
        if let Some(goal) = &record.lifetime_summary.goal {
            for metric in &goal.metrics {
                if seen.insert(metric.key.as_str()) {
                    metric_keys.push(metric.key.as_str());
                }
            }
        }
    }

    let mut output = String::new();
    let header = SUMMARY_CSV_COLUMNS
        .iter()
        .map(|column| column.to_string())
        .chain(metric_keys.iter().map(|key| format!("metric:{key}")))
        .collect::<Vec<_>>();
    push_csv_row(&mut output, &header);

    for record in records {
        let campaign = &record.campaign;
        let summary = &record.lifetime_summary;
        let cost = summary.cost.as_ref();
        let goal = summary.goal.as_ref();
        let mut row = vec![
            campaign.campaign_id.clone(),
            text(&campaign.name),
            number(campaign.status),
            number(campaign.create_time),
            number(campaign.send_time),
            number(campaign.end_time),
            text(&campaign.waba_id),
            text(&campaign.business_phone),
            text(&campaign.template_name),
            text(&campaign.template_language),
            summary.outcome.clone(),
            text(&summary.reason_code),
            cost.map(|value| value.amount.clone()).unwrap_or_default(),
            cost.map(|value| value.currency.clone()).unwrap_or_default(),
            goal.map(|value| value.status.clone()).unwrap_or_default(),
            goal.map(|value| text(&value.label)).unwrap_or_default(),
            number(goal.and_then(|value| value.complete_count)),
        ];
        for key in &metric_keys {
            row.push(
                goal.and_then(|value| value.metrics.iter().find(|metric| metric.key == *key))
                    .map(|metric| metric.value.clone())
                    .unwrap_or_default(),
            );
        }
        push_csv_row(&mut output, &row);
    }
    output
}

fn text(value: &Option<String>) -> String {
    value.clone().unwrap_or_default()
}

fn number<T: ToString>(value: Option<T>) -> String {
    value.map(|value| value.to_string()).unwrap_or_default()
}

fn push_csv_row(output: &mut String, fields: &[String]) {
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            output.push(',');
        }
        output.push_str(&csv_field(field));
    }
    output.push_str("\r\n");
}

/// Escapes one field according to RFC 4180.
fn csv_field(value: &str) -> std::borrow::Cow<'_, str> {
    if value.contains([',', '"', '\r', '\n']) {
        std::borrow::Cow::Owned(format!("\"{}\"", value.replace('"', "\"\"")))
    } else {
        std::borrow::Cow::Borrowed(value)
    }
}

pub async fn export_messages(
    client: &DashboardClient,
    config_path: &Path,
    args: CampaignExportArgs,
) -> Result<()> {
    validate_filter(&args.filter)?;
    let config = Config::load(config_path)?;
    let idempotency_key = args
        .idempotency_key
        .clone()
        .unwrap_or_else(export::new_idempotency_key);
    let request = CampaignMessageExportRequest::from(&args);
    let task = client
        .create_campaign_message_export(&config.auth.access_token, &idempotency_key, &request)
        .await?
        .require_data("Campaign message export")?;
    export::finish_created_task(client, &config, task, args.wait).await
}

fn validate_timezone(timezone: &str) -> Result<Tz> {
    timezone
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid IANA timezone: {timezone}"))
}

fn validate_filter(filter: &CampaignMessageFilterArgs) -> Result<()> {
    validate_campaign_ids(&filter.campaign_ids)?;
    validate_window(filter.start_time, filter.end_time, &filter.timezone)
}

fn validate_optional_campaign_ids(values: &[String]) -> Result<()> {
    if values.is_empty() {
        return Ok(());
    }
    validate_campaign_ids(values)
}

fn validate_campaign_ids(values: &[String]) -> Result<()> {
    if values.is_empty() || values.len() > 100 {
        anyhow::bail!("Campaign commands require 1 to 100 Campaign IDs");
    }
    let mut unique = HashSet::with_capacity(values.len());
    for value in values {
        if value.trim().is_empty() || value.len() > 64 {
            anyhow::bail!("Campaign IDs must contain 1 to 64 non-whitespace characters");
        }
        if !unique.insert(value) {
            anyhow::bail!("Campaign IDs must be unique");
        }
    }
    Ok(())
}

fn validate_window(start_time: i64, end_time: i64, timezone: &str) -> Result<()> {
    if start_time < 0 || end_time <= start_time {
        anyhow::bail!("Campaign time range must satisfy 0 <= start-time < end-time");
    }
    let zone = validate_timezone(timezone)?;
    let start = Utc
        .timestamp_millis_opt(start_time)
        .single()
        .context("Campaign start-time is outside the supported timestamp range")?;
    let end = Utc
        .timestamp_millis_opt(end_time)
        .single()
        .context("Campaign end-time is outside the supported timestamp range")?;
    let max_end = start
        .with_timezone(&zone)
        .checked_add_days(Days::new(90))
        .context("the 90-day boundary falls in a timezone transition; choose a nearby start-time")?
        .with_timezone(&Utc);
    if end > max_end {
        anyhow::bail!("Campaign time range may not exceed 90 natural days in {timezone}");
    }
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignSearchRequest {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub campaign_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waba_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub business_phones: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub template_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create_time_gte: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create_time_lt: Option<i64>,
    pub page_no: u32,
    pub page_size: u32,
}

impl From<CampaignListArgs> for CampaignSearchRequest {
    fn from(value: CampaignListArgs) -> Self {
        Self {
            campaign_ids: value.campaign_ids,
            name: value.name,
            waba_ids: value.waba_ids,
            business_phones: value.business_phones,
            template_ids: value.template_ids,
            template_name: value.template_name,
            statuses: value.statuses,
            create_time_gte: value.create_time_gte,
            create_time_lt: value.create_time_lt,
            page_no: value.page_no,
            page_size: value.page_size,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignMessageSearchRequest {
    pub campaign_ids: Vec<String>,
    pub start_time: i64,
    pub end_time: i64,
    pub timezone: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub template_names: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub business_phones: Vec<String>,
    pub limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl From<CampaignMessagesArgs> for CampaignMessageSearchRequest {
    fn from(value: CampaignMessagesArgs) -> Self {
        Self {
            campaign_ids: value.filter.campaign_ids,
            start_time: value.filter.start_time,
            end_time: value.filter.end_time,
            timezone: value.filter.timezone,
            statuses: value.filter.statuses,
            template_names: value.filter.template_names,
            business_phones: value.filter.business_phones,
            limit: value.limit,
            cursor: value.cursor,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignAnalyticsRequest {
    pub campaign_ids: Vec<String>,
    pub start_time: i64,
    pub end_time: i64,
    pub timezone: String,
    pub dimensions: Vec<String>,
}

impl From<CampaignAnalyticsArgs> for CampaignAnalyticsRequest {
    fn from(value: CampaignAnalyticsArgs) -> Self {
        Self {
            campaign_ids: value.campaign_ids,
            start_time: value.start_time,
            end_time: value.end_time,
            timezone: value.timezone,
            dimensions: value
                .dimensions
                .into_iter()
                .map(|item| item.as_api_value().to_string())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignAnalyticsSummaryRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub campaign_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<i64>,
    pub timezone: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl TryFrom<&CampaignAnalyticsSummaryArgs> for CampaignAnalyticsSummaryRequest {
    type Error = anyhow::Error;

    fn try_from(value: &CampaignAnalyticsSummaryArgs) -> Result<Self> {
        match (&value.campaign_id, value.start_time, value.end_time) {
            (Some(campaign_id), None, None) => {
                if campaign_id.trim().is_empty() || campaign_id.len() > 64 {
                    anyhow::bail!("Campaign IDs must contain 1 to 64 non-whitespace characters");
                }
                validate_timezone(&value.timezone)?;
            }
            (None, Some(start_time), Some(end_time)) => {
                validate_window(start_time, end_time, &value.timezone)?;
            }
            _ => anyhow::bail!(
                "Provide either --campaign-id or both --start-time and --end-time, not both"
            ),
        }
        Ok(Self {
            campaign_id: value.campaign_id.clone(),
            start_time: value.start_time,
            end_time: value.end_time,
            timezone: value.timezone.clone(),
            cursor: None,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignMessageExportRequest {
    pub campaign_ids: Vec<String>,
    pub start_time: i64,
    pub end_time: i64,
    pub timezone: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub template_names: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub business_phones: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
}

impl From<&CampaignExportArgs> for CampaignMessageExportRequest {
    fn from(value: &CampaignExportArgs) -> Self {
        Self {
            campaign_ids: value.filter.campaign_ids.clone(),
            start_time: value.filter.start_time,
            end_time: value.filter.end_time,
            timezone: value.filter.timezone.clone(),
            statuses: value.filter.statuses.clone(),
            template_names: value.filter.template_names.clone(),
            business_phones: value.filter.business_phones.clone(),
            file_name: value.file_name.clone(),
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignPage {
    pub page_no: u64,
    pub page_size: u64,
    pub total_count: u64,
    pub total_page: u64,
    #[serde(default)]
    pub records: Vec<Campaign>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Campaign {
    pub campaign_id: String,
    pub name: Option<String>,
    pub business_phone: Option<String>,
    pub waba_id: Option<String>,
    pub template_id: Option<String>,
    pub template_name: Option<String>,
    pub template_language: Option<String>,
    pub status: Option<i32>,
    pub create_time: Option<i64>,
    pub send_time: Option<i64>,
    pub end_time: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignMessage {
    pub message_id: String,
    pub campaign_id: String,
    pub waba_id: Option<String>,
    pub business_phone: Option<String>,
    pub recipient: Option<String>,
    pub message_type: Option<String>,
    pub template_name: Option<String>,
    pub template_language: Option<String>,
    pub status: Option<String>,
    pub error_code: Option<String>,
    pub create_time: Option<i64>,
    pub send_time: Option<i64>,
    pub deliver_time: Option<i64>,
    pub read_time: Option<i64>,
    pub fail_time: Option<i64>,
    pub click_count: Option<u64>,
    pub reply_count: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignAnalytics {
    pub window_start: i64,
    pub window_end: i64,
    pub timezone: String,
    #[serde(default)]
    pub data_points: Vec<CampaignAnalyticsDataPoint>,
    #[serde(default)]
    pub campaign_lifetime_metrics: Vec<CampaignLifetimeMetric>,
    #[serde(default)]
    pub availability: Vec<CampaignAnalyticsAvailability>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignLifetimeMetric {
    pub campaign_id: String,
    pub clicked: u64,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime_summary: Option<CampaignLifetimeSummary>,
}

/// One page of `/api/cli/v1/campaigns/analytics-summary`; paging fields live inside `data`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignAnalyticsSummary {
    pub summary: CampaignAnalyticsSummaryCounts,
    #[serde(default)]
    pub records: Vec<CampaignSummaryRecord>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// All pages merged for output; cursors are intentionally omitted.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignAnalyticsSummaryExport {
    pub summary: CampaignAnalyticsSummaryCounts,
    pub records: Vec<CampaignSummaryRecord>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CampaignAnalyticsSummaryCounts {
    pub matched: u64,
    pub succeeded: u64,
    pub unavailable: u64,
    pub failed: u64,
}

impl CampaignAnalyticsSummaryCounts {
    fn add(&mut self, other: &Self) {
        self.matched = self.matched.saturating_add(other.matched);
        self.succeeded = self.succeeded.saturating_add(other.succeeded);
        self.unavailable = self.unavailable.saturating_add(other.unavailable);
        self.failed = self.failed.saturating_add(other.failed);
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignSummaryRecord {
    pub campaign: CampaignSummaryCampaign,
    pub lifetime_summary: CampaignLifetimeSummary,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignSummaryCampaign {
    pub campaign_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub status: Option<i32>,
    #[serde(default)]
    pub create_time: Option<i64>,
    #[serde(default)]
    pub send_time: Option<i64>,
    #[serde(default)]
    pub end_time: Option<i64>,
    #[serde(default)]
    pub waba_id: Option<String>,
    #[serde(default)]
    pub business_phone: Option<String>,
    #[serde(default)]
    pub template_name: Option<String>,
    #[serde(default)]
    pub template_language: Option<String>,
}

/// Campaign lifetime Cost, Goal and Metrics, shared by `analytics` and `analytics-summary`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignLifetimeSummary {
    /// `OK`, `UNAVAILABLE` or `FAILED`.
    pub outcome: String,
    #[serde(default)]
    pub reason_code: Option<String>,
    #[serde(default)]
    pub cost: Option<CampaignCost>,
    #[serde(default)]
    pub goal: Option<CampaignGoalSummary>,
}

impl CampaignLifetimeSummary {
    pub fn is_failed(&self) -> bool {
        self.outcome == "FAILED"
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignCost {
    pub amount: String,
    pub currency: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignGoalSummary {
    pub status: String,
    #[serde(default)]
    pub reason_code: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub definition: Option<CampaignGoalDefinition>,
    #[serde(default)]
    pub complete_count: Option<u64>,
    #[serde(default)]
    pub metrics: Vec<CampaignGoalMetric>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignGoalDefinition {
    #[serde(rename = "type")]
    pub goal_type: String,
    #[serde(default)]
    pub event_name: Option<String>,
    #[serde(default)]
    pub attribute_key: Option<String>,
    #[serde(default)]
    pub operator: Option<String>,
    #[serde(default)]
    pub expected_value: Option<String>,
    #[serde(default)]
    pub attribution_window_minutes: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignGoalMetric {
    pub key: String,
    #[serde(default)]
    pub label: Option<String>,
    pub value: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignAnalyticsDataPoint {
    pub campaign_id: Option<String>,
    pub template_name: Option<String>,
    pub template_language: Option<String>,
    pub business_phone: Option<String>,
    pub date: Option<String>,
    pub status: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub total: Option<u64>,
    pub sent: Option<u64>,
    pub delivered: Option<u64>,
    pub read: Option<u64>,
    pub failed: Option<u64>,
    pub replied: Option<u64>,
    pub flow_replied: Option<u64>,
    pub converted: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CampaignAnalyticsAvailability {
    pub source: String,
    pub available: bool,
    pub scope: Option<String>,
    pub fresh_through: Option<i64>,
    pub reason_code: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_fallback_creates_target_exclusively_and_never_replaces_it() {
        let directory = tempfile::tempdir().unwrap();
        // A missing temporary makes the hard link fail with something other than
        // AlreadyExists, which exercises the fallback for filesystems without hard links.
        let missing_temporary = directory.path().join(".missing.tmp");
        let target = directory.path().join("summary.csv");

        publish_without_overwrite(&missing_temporary, &target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");

        let error = publish_without_overwrite(&missing_temporary, &target, b"second").unwrap_err();
        assert!(error.to_string().contains("already exists"), "{error:#}");
        assert_eq!(fs::read(&target).unwrap(), b"first");
    }

    #[test]
    fn write_new_file_refuses_existing_target_and_cleans_temporaries() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("summary.json");
        write_new_file(&target, b"{}").unwrap();
        assert!(write_new_file(&target, b"[]").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"{}");
        let leftovers: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn validates_natural_days_across_dst() {
        let zone: Tz = "America/New_York".parse().unwrap();
        let start = zone
            .with_ymd_and_hms(2026, 8, 1, 12, 0, 0)
            .single()
            .unwrap();
        let end = start.checked_add_days(Days::new(90)).unwrap();

        validate_window(
            start.timestamp_millis(),
            end.timestamp_millis(),
            "America/New_York",
        )
        .unwrap();
        assert!(validate_window(
            start.timestamp_millis(),
            (end + chrono::Duration::milliseconds(1)).timestamp_millis(),
            "America/New_York",
        )
        .is_err());
    }

    #[test]
    fn escapes_csv_fields_per_rfc_4180() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("line\nbreak"), "\"line\nbreak\"");
        assert_eq!(csv_field("carriage\rreturn"), "\"carriage\rreturn\"");
        assert_eq!(csv_field(""), "");
    }

    #[test]
    fn summary_request_validates_mode_and_window() {
        let args = |campaign_id: Option<&str>, start: Option<i64>, end: Option<i64>, tz: &str| {
            CampaignAnalyticsSummaryArgs {
                campaign_id: campaign_id.map(str::to_string),
                start_time: start,
                end_time: end,
                timezone: tz.into(),
                format: CampaignSummaryFormat::Json,
                output: None,
            }
        };
        let single =
            CampaignAnalyticsSummaryRequest::try_from(&args(Some("campaign-1"), None, None, "UTC"))
                .unwrap();
        assert_eq!(
            serde_json::to_value(single).unwrap(),
            json!({"campaignId": "campaign-1", "timezone": "UTC"})
        );
        let batch = CampaignAnalyticsSummaryRequest::try_from(&args(None, Some(1), Some(2), "UTC"))
            .unwrap();
        assert_eq!(
            serde_json::to_value(batch).unwrap(),
            json!({"startTime": 1, "endTime": 2, "timezone": "UTC"})
        );
        let ninety_one_days = 91 * 24 * 60 * 60 * 1000;
        for invalid in [
            args(Some(" "), None, None, "UTC"),
            args(Some("campaign-1"), None, None, "Mars/Base"),
            args(Some("campaign-1"), Some(1), Some(2), "UTC"),
            args(None, Some(1), None, "UTC"),
            args(None, Some(2), Some(1), "UTC"),
            args(None, Some(0), Some(ninety_one_days), "UTC"),
        ] {
            assert!(CampaignAnalyticsSummaryRequest::try_from(&invalid).is_err());
        }
    }

    #[test]
    fn rejects_duplicate_or_excessive_campaign_ids() {
        assert!(validate_campaign_ids(&["campaign-1".into(), "campaign-1".into()]).is_err());
        assert!(validate_campaign_ids(&vec!["campaign".into(); 101]).is_err());
    }

    #[test]
    fn serializes_message_filters_without_empty_arrays() {
        let request = CampaignMessageSearchRequest::from(CampaignMessagesArgs {
            filter: CampaignMessageFilterArgs {
                campaign_ids: vec!["campaign-1".into()],
                start_time: 1,
                end_time: 2,
                timezone: "UTC".into(),
                statuses: Vec::new(),
                template_names: Vec::new(),
                business_phones: Vec::new(),
            },
            limit: 100,
            cursor: None,
        });
        let value = serde_json::to_value(request).unwrap();

        assert_eq!(value["campaignIds"], json!(["campaign-1"]));
        assert!(value.get("statuses").is_none());
        assert!(value.get("cursor").is_none());
    }
}
