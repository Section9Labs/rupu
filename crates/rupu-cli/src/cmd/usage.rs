//! `rupu usage` — usage reporting across transcripts + workflow run metadata.
//!
//! Default view: last 30 days, composite breakdown by `(provider, model, agent)`
//! plus a summary table. Structured output supports `table`, `json`, and `csv`.

use crate::cmd::usage_report::{
    backfill_standalone_metadata, StandaloneMetadataBackfillStats, UsageDataset, UsageFact,
    UsageFilter,
};
use crate::output::formats::OutputFormat;
use crate::output::report::{self, CollectionOutput};
use crate::paths;
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand, ValueEnum};
use comfy_table::Cell;
use rupu_transcript::TimeWindow;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::process::ExitCode;

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageGroupBy {
    Composite,
    Provider,
    Model,
    Agent,
    Workflow,
    Repo,
    Day,
}

#[derive(Args, Debug, Clone, Default)]
pub struct UsageScopeArgs {
    /// Only count runs whose `started_at` is at or after this timestamp.
    /// RFC-3339 / ISO-8601 (`2026-05-01T00:00:00Z`) or relative (`7d`, `24h`, `30m`).
    #[arg(long)]
    pub since: Option<String>,
    /// Only count runs whose `started_at` is at or before this timestamp.
    #[arg(long)]
    pub until: Option<String>,
    /// Filter to one repo ref, for example `github:Section9Labs/rupu`.
    #[arg(long)]
    pub repo: Option<String>,
    /// Filter to one issue ref, for example `github:Section9Labs/rupu/issues/42`.
    #[arg(long)]
    pub issue: Option<String>,
    /// Filter to one workflow name.
    #[arg(long)]
    pub workflow: Option<String>,
    /// Filter to one agent name.
    #[arg(long)]
    pub agent: Option<String>,
    /// Filter to one provider id.
    #[arg(long)]
    pub provider: Option<String>,
    /// Filter to one model id.
    #[arg(long)]
    pub model: Option<String>,
    /// Filter to one worker id.
    #[arg(long)]
    pub worker: Option<String>,
    /// Filter to one backend id.
    #[arg(long)]
    pub backend: Option<String>,
    /// Filter to one trigger source (`run_cli`, `workflow_cli`, `autoflow`, ...).
    #[arg(long)]
    pub trigger: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum UsageCommand {
    /// Show per-run usage rows.
    Runs(Box<UsageRunsArgs>),
    /// Backfill metadata sidecars for older standalone transcripts.
    Backfill(UsageBackfillArgs),
}

#[derive(Args, Debug, Clone, Default)]
pub struct UsageRunsArgs {
    #[command(flatten)]
    pub scope: UsageScopeArgs,
    /// Only show failed runs.
    #[arg(long)]
    pub failed: bool,
    /// Filter to one run status.
    #[arg(long)]
    pub status: Option<String>,
    /// Show only the N most expensive runs.
    #[arg(long)]
    pub top_cost: Option<usize>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct UsageBackfillArgs {
    /// Rewrite existing standalone sidecars instead of skipping them.
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug)]
pub struct UsageArgs {
    #[command(flatten)]
    pub scope: UsageScopeArgs,
    /// Group the main report by one dimension.
    #[arg(long, value_enum, default_value_t = UsageGroupBy::Composite)]
    pub group_by: UsageGroupBy,
    #[command(subcommand)]
    pub command: Option<UsageCommand>,
}

pub async fn handle(args: UsageArgs, global_format: Option<OutputFormat>) -> ExitCode {
    let result = run(args, global_format).await;
    match result {
        Ok(()) => ExitCode::from(0),
        Err(e) => crate::output::diag::fail(e),
    }
}

pub fn ensure_output_format(_args: &UsageArgs, format: OutputFormat) -> anyhow::Result<()> {
    crate::output::formats::ensure_supported("usage", format, report::TABLE_JSON_CSV)
}

async fn run(args: UsageArgs, global_format: Option<OutputFormat>) -> anyhow::Result<()> {
    let global = paths::global_dir()?;
    let pwd = std::env::current_dir()?;
    let project_root = paths::project_root_for(&pwd)?;
    let cfg = layered_config(&global, project_root.as_deref(), &pwd);
    let prefs = crate::cmd::ui::UiPrefs::resolve(&cfg.ui, false, None, None, None);

    match args.command {
        Some(UsageCommand::Runs(run_args)) => render_run_view(
            &global,
            project_root.as_deref(),
            &cfg,
            &prefs,
            *run_args,
            global_format,
        ),
        Some(UsageCommand::Backfill(backfill_args)) => render_backfill_view(
            &global,
            project_root.as_deref(),
            &prefs,
            backfill_args,
            global_format,
        ),
        None => render_breakdown_view(
            &global,
            project_root.as_deref(),
            &cfg,
            &prefs,
            args.scope,
            args.group_by,
            global_format,
        ),
    }
}

fn render_backfill_view(
    global: &std::path::Path,
    project_root: Option<&std::path::Path>,
    prefs: &crate::cmd::ui::UiPrefs,
    args: UsageBackfillArgs,
    global_format: Option<OutputFormat>,
) -> anyhow::Result<()> {
    let stats = backfill_standalone_metadata(global, project_root, args.force)?;
    let report = UsageBackfillReport {
        kind: "usage_backfill",
        version: 1,
        force: args.force,
        summary: stats.clone(),
        rows: vec![UsageBackfillRow::from_stats(&stats)],
    };

    let output = UsageBackfillOutput {
        prefs: prefs.clone(),
        report,
    };
    report::emit_collection(global_format, &output)
}

fn render_breakdown_view(
    global: &std::path::Path,
    project_root: Option<&std::path::Path>,
    cfg: &rupu_config::Config,
    prefs: &crate::cmd::ui::UiPrefs,
    scope: UsageScopeArgs,
    group_by: UsageGroupBy,
    global_format: Option<OutputFormat>,
) -> anyhow::Result<()> {
    let window = resolve_window(&scope)?;
    let dataset = UsageDataset::load(global, project_root, window.window())?;
    let filtered = dataset.filtered(&scope_filter(&scope, None, false));
    let summary = build_summary(&filtered, &cfg.pricing);
    let rows = build_breakdown_rows(&filtered.facts, group_by, &cfg.pricing);
    let report = UsageBreakdownReport {
        kind: "usage_breakdown",
        version: 1,
        window: window.to_output(),
        filters: UsageFiltersOutput::from_scope(&scope, None, false),
        group_by,
        summary,
        rows,
    };

    let csv_rows = rows_to_breakdown_csv_rows(&report.rows);
    let output = UsageBreakdownOutput {
        prefs: prefs.clone(),
        report,
        csv_rows,
    };
    report::emit_collection(global_format, &output)
}

fn render_run_view(
    global: &std::path::Path,
    project_root: Option<&std::path::Path>,
    cfg: &rupu_config::Config,
    prefs: &crate::cmd::ui::UiPrefs,
    args: UsageRunsArgs,
    global_format: Option<OutputFormat>,
) -> anyhow::Result<()> {
    let window = resolve_window(&args.scope)?;
    let dataset = UsageDataset::load(global, project_root, window.window())?;
    let filtered = dataset.filtered(&scope_filter(
        &args.scope,
        args.status.as_deref(),
        args.failed,
    ));
    let summary = build_summary(&filtered, &cfg.pricing);
    let rows = build_run_rows(&filtered, &cfg.pricing, args.top_cost);
    let report = UsageRunsReport {
        kind: "usage_runs",
        version: 1,
        window: window.to_output(),
        filters: UsageFiltersOutput::from_scope(&args.scope, args.status.as_deref(), args.failed),
        summary,
        rows,
    };

    let csv_rows = rows_to_run_csv_rows(&report.rows);
    let output = UsageRunsOutput {
        prefs: prefs.clone(),
        report,
        csv_rows,
    };
    report::emit_collection(global_format, &output)
}

fn layered_config(
    global: &std::path::Path,
    project_root: Option<&std::path::Path>,
    run_dir: &std::path::Path,
) -> rupu_config::Config {
    paths::load_config_for_display(global, project_root, run_dir, true)
}

#[derive(Debug, Clone, Copy, Serialize)]
struct ResolvedWindow {
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
    default_last_30d: bool,
}

impl ResolvedWindow {
    fn window(self) -> TimeWindow {
        TimeWindow {
            since: self.since,
            until: self.until,
        }
    }

    fn to_output(self) -> UsageWindowOutput {
        UsageWindowOutput {
            since: self.since,
            until: self.until,
            default_last_30d: self.default_last_30d,
            label: format_window_label(self),
        }
    }
}

fn resolve_window(scope: &UsageScopeArgs) -> anyhow::Result<ResolvedWindow> {
    let since = scope
        .since
        .as_deref()
        .map(parse_time_arg)
        .transpose()
        .map_err(|e| anyhow::anyhow!("--since: {e}"))?;
    let until = scope
        .until
        .as_deref()
        .map(parse_time_arg)
        .transpose()
        .map_err(|e| anyhow::anyhow!("--until: {e}"))?;
    if since.is_none() && until.is_none() {
        return Ok(ResolvedWindow {
            since: Some(Utc::now() - chrono::Duration::days(30)),
            until: None,
            default_last_30d: true,
        });
    }
    Ok(ResolvedWindow {
        since,
        until,
        default_last_30d: false,
    })
}

fn scope_filter(scope: &UsageScopeArgs, status: Option<&str>, failed: bool) -> UsageFilter {
    UsageFilter {
        repo_ref: scope.repo.clone(),
        issue_ref: scope.issue.clone(),
        workflow_name: scope.workflow.clone(),
        agent: scope.agent.clone(),
        provider: scope.provider.clone(),
        model: scope.model.clone(),
        worker_id: scope.worker.clone(),
        backend_id: scope.backend.clone(),
        trigger_source: scope.trigger.clone(),
        status: status.map(str::to_string),
        failed_only: failed,
    }
}

/// Accept either a full RFC-3339 timestamp (`2026-05-01T00:00:00Z`)
/// or a relative shorthand (`7d`, `24h`, `30m`, `90s`). Relative
/// forms are interpreted as "now minus that duration" — useful for
/// `--since 7d`. Bare numbers (no unit) are rejected.
fn parse_time_arg(s: &str) -> Result<DateTime<Utc>, String> {
    let s = s.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Ok(dt.with_timezone(&Utc));
    }
    let (num_part, unit) = s.split_at(
        s.char_indices()
            .find(|(_, c)| c.is_alphabetic())
            .map(|(i, _)| i)
            .ok_or_else(|| {
                format!("`{s}` is not RFC-3339 and has no unit (try `7d` / `24h` / `30m`)")
            })?,
    );
    if num_part.is_empty() {
        return Err(format!(
            "`{s}` is missing a number before the unit (try `7d` / `24h` / `30m`)"
        ));
    }
    let n: i64 = num_part
        .parse()
        .map_err(|e| format!("invalid number `{num_part}`: {e}"))?;
    let dur = match unit {
        "s" => chrono::Duration::seconds(n),
        "m" => chrono::Duration::minutes(n),
        "h" => chrono::Duration::hours(n),
        "d" => chrono::Duration::days(n),
        "w" => chrono::Duration::weeks(n),
        other => return Err(format!("unknown unit `{other}` (expected s/m/h/d/w)")),
    };
    Ok(Utc::now() - dur)
}

#[derive(Debug, Clone, Default, Serialize)]
struct CostTally {
    sum_usd: f64,
    priced_items: u64,
    unpriced_items: u64,
    /// Items priced, but not exactly (see `price_row`).
    inexact_items: u64,
}

impl CostTally {
    fn add(&mut self, cost: Option<rupu_config::PricedCost>) {
        match cost {
            Some(c) => {
                self.sum_usd += c.usd;
                self.priced_items += 1;
                if c.partial {
                    self.inexact_items += 1;
                }
            }
            None => self.unpriced_items += 1,
        }
    }

    fn cost_usd(&self) -> Option<f64> {
        (self.priced_items > 0).then_some(self.sum_usd)
    }

    fn partial(&self) -> bool {
        (self.priced_items > 0 && self.unpriced_items > 0) || self.inexact_items > 0
    }
}

#[derive(Debug, Clone, Serialize)]
struct UsageTopEntry {
    key: String,
    total_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    cost_partial: bool,
}

#[derive(Debug, Clone, Serialize)]
struct UsageSummary {
    total_input_tokens: u64,
    total_output_tokens: u64,
    total_cached_tokens: u64,
    /// Prompt-cache writes — a subset of `total_input_tokens`. JSON only
    /// (the CSV/table layouts are unchanged).
    total_cache_write_tokens: u64,
    total_tokens: u64,
    total_runs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    total_cost_usd: Option<f64>,
    cost_partial: bool,
    top_providers: Vec<UsageTopEntry>,
    top_models: Vec<UsageTopEntry>,
    top_agents: Vec<UsageTopEntry>,
}

#[derive(Debug, Clone, Serialize)]
struct UsageFiltersOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workflow: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    failed_only: bool,
}

impl UsageFiltersOutput {
    fn from_scope(scope: &UsageScopeArgs, status: Option<&str>, failed_only: bool) -> Self {
        Self {
            repo: scope.repo.clone(),
            issue: scope.issue.clone(),
            workflow: scope.workflow.clone(),
            agent: scope.agent.clone(),
            provider: scope.provider.clone(),
            model: scope.model.clone(),
            worker: scope.worker.clone(),
            backend: scope.backend.clone(),
            trigger: scope.trigger.clone(),
            status: status.map(str::to_string),
            failed_only,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct UsageWindowOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    until: Option<DateTime<Utc>>,
    default_last_30d: bool,
    label: String,
}

#[derive(Debug, Clone, Serialize)]
struct UsageBreakdownReport {
    kind: &'static str,
    version: u8,
    window: UsageWindowOutput,
    filters: UsageFiltersOutput,
    group_by: UsageGroupBy,
    summary: UsageSummary,
    rows: Vec<UsageBreakdownRow>,
}

#[derive(Debug, Clone, Serialize)]
struct UsageRunsReport {
    kind: &'static str,
    version: u8,
    window: UsageWindowOutput,
    filters: UsageFiltersOutput,
    summary: UsageSummary,
    rows: Vec<UsageRunRow>,
}

#[derive(Debug, Clone, Serialize)]
struct UsageBackfillReport {
    kind: &'static str,
    version: u8,
    force: bool,
    summary: StandaloneMetadataBackfillStats,
    rows: Vec<UsageBackfillRow>,
}

struct UsageBreakdownOutput {
    prefs: crate::cmd::ui::UiPrefs,
    report: UsageBreakdownReport,
    csv_rows: Vec<UsageBreakdownCsvRow>,
}

impl CollectionOutput for UsageBreakdownOutput {
    type JsonReport = UsageBreakdownReport;
    type CsvRow = UsageBreakdownCsvRow;

    fn command_name(&self) -> &'static str {
        "usage"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.csv_rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&[
            "group",
            "provider",
            "model",
            "agent",
            "workflow",
            "repo",
            "day",
            "input_tokens",
            "output_tokens",
            "cached_tokens",
            "runs",
            "cost_usd",
            "cost_partial",
        ])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        print_breakdown_table(&self.report, &self.prefs);
        Ok(())
    }
}

struct UsageRunsOutput {
    prefs: crate::cmd::ui::UiPrefs,
    report: UsageRunsReport,
    csv_rows: Vec<UsageRunCsvRow>,
}

impl CollectionOutput for UsageRunsOutput {
    type JsonReport = UsageRunsReport;
    type CsvRow = UsageRunCsvRow;

    fn command_name(&self) -> &'static str {
        "usage runs"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.csv_rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&[
            "started_at",
            "run_id",
            "source",
            "status",
            "workflow",
            "repo",
            "issue",
            "worker",
            "backend",
            "trigger",
            "providers",
            "models",
            "agents",
            "input_tokens",
            "output_tokens",
            "cached_tokens",
            "cost_usd",
            "cost_partial",
        ])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        print_run_table(&self.report, &self.prefs);
        Ok(())
    }
}

struct UsageBackfillOutput {
    prefs: crate::cmd::ui::UiPrefs,
    report: UsageBackfillReport,
}

impl CollectionOutput for UsageBackfillOutput {
    type JsonReport = UsageBackfillReport;
    type CsvRow = UsageBackfillRow;

    fn command_name(&self) -> &'static str {
        "usage backfill"
    }

    fn json_report(&self) -> &Self::JsonReport {
        &self.report
    }

    fn csv_rows(&self) -> &[Self::CsvRow] {
        &self.report.rows
    }

    fn csv_headers(&self) -> Option<&'static [&'static str]> {
        Some(&[
            "scanned",
            "referenced_workflow_transcripts",
            "existing_sidecars",
            "backfilled",
            "unresolved_workspace",
            "unreadable_transcripts",
        ])
    }

    fn render_table(&self) -> anyhow::Result<()> {
        print_backfill_table(&self.report, &self.prefs);
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize)]
struct UsageBreakdownRow {
    group: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workflow: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    day: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    /// Prompt-cache writes (JSON only).
    cache_write_tokens: u64,
    runs: u64,
    /// A list-price estimate: each call priced at its model's list rates
    /// for the tier its own input put it in.
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    cost_partial: bool,
    /// When the group includes the model: the models the provider reported
    /// serving for it when they differed (an alias). JSON only; pricing
    /// stays on the requested model.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    served_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct UsageBreakdownCsvRow {
    group: String,
    provider: String,
    model: String,
    agent: String,
    workflow: String,
    repo: String,
    day: String,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    runs: u64,
    cost_usd: String,
    cost_partial: bool,
}

#[derive(Debug, Clone, Serialize)]
struct UsageRunRow {
    started_at: DateTime<Utc>,
    run_id: String,
    source: String,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    workflow: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    trigger: Option<String>,
    providers: String,
    models: String,
    agents: String,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    /// Prompt-cache writes (JSON only).
    cache_write_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    cost_partial: bool,
}

#[derive(Debug, Clone, Serialize)]
struct UsageRunCsvRow {
    started_at: DateTime<Utc>,
    run_id: String,
    source: String,
    status: String,
    workflow: String,
    repo: String,
    issue: String,
    worker: String,
    backend: String,
    trigger: String,
    providers: String,
    models: String,
    agents: String,
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    cost_usd: String,
    cost_partial: bool,
}

#[derive(Debug, Clone, Serialize)]
struct UsageBackfillRow {
    scanned: u64,
    referenced_workflow_transcripts: u64,
    existing_sidecars: u64,
    backfilled: u64,
    unresolved_workspace: u64,
    unreadable_transcripts: u64,
}

impl UsageBackfillRow {
    fn from_stats(stats: &StandaloneMetadataBackfillStats) -> Self {
        Self {
            scanned: stats.scanned,
            referenced_workflow_transcripts: stats.referenced_workflow_transcripts,
            existing_sidecars: stats.existing_sidecars,
            backfilled: stats.backfilled,
            unresolved_workspace: stats.unresolved_workspace,
            unreadable_transcripts: stats.unreadable_transcripts,
        }
    }
}

#[derive(Default)]
struct GroupAccumulator {
    input_tokens: u64,
    output_tokens: u64,
    cached_tokens: u64,
    cache_write_tokens: u64,
    run_ids: BTreeSet<String>,
    cost: CostTally,
}

fn build_summary(dataset: &UsageDataset, pricing: &rupu_config::PricingConfig) -> UsageSummary {
    let totals = dataset.totals();
    let total_cost = dataset
        .facts
        .iter()
        .fold(CostTally::default(), |mut tally, fact| {
            tally.add(cost_for_fact(fact, pricing));
            tally
        });
    UsageSummary {
        total_input_tokens: totals.input_tokens,
        total_output_tokens: totals.output_tokens,
        total_cached_tokens: totals.cached_tokens,
        total_cache_write_tokens: totals.cache_write_tokens,
        total_tokens: totals.input_tokens + totals.output_tokens,
        total_runs: totals.runs,
        total_cost_usd: total_cost.cost_usd(),
        cost_partial: total_cost.partial(),
        top_providers: top_entries(dataset, pricing, UsageGroupBy::Provider),
        top_models: top_entries(dataset, pricing, UsageGroupBy::Model),
        top_agents: top_entries(dataset, pricing, UsageGroupBy::Agent),
    }
}

fn top_entries(
    dataset: &UsageDataset,
    pricing: &rupu_config::PricingConfig,
    group_by: UsageGroupBy,
) -> Vec<UsageTopEntry> {
    build_breakdown_rows(&dataset.facts, group_by, pricing)
        .into_iter()
        .take(3)
        .map(|row| UsageTopEntry {
            key: row.group,
            total_tokens: row.input_tokens + row.output_tokens,
            cost_usd: row.cost_usd,
            cost_partial: row.cost_partial,
        })
        .collect()
}

fn build_breakdown_rows(
    facts: &[UsageFact],
    group_by: UsageGroupBy,
    pricing: &rupu_config::PricingConfig,
) -> Vec<UsageBreakdownRow> {
    let mut grouped: BTreeMap<String, (UsageBreakdownRow, GroupAccumulator)> = BTreeMap::new();
    for fact in facts {
        let mut row = row_template(group_by, fact);
        let entry = grouped
            .entry(row.group.clone())
            .or_insert_with(|| (row.clone(), GroupAccumulator::default()));
        row = entry.0.clone();
        let acc = &mut entry.1;
        acc.input_tokens += fact.input_tokens;
        acc.output_tokens += fact.output_tokens;
        acc.cached_tokens += fact.cached_tokens;
        acc.cache_write_tokens += fact.cache_write_tokens;
        acc.run_ids.insert(fact.run_id.clone());
        acc.cost.add(cost_for_fact(fact, pricing));
        if matches!(group_by, UsageGroupBy::Model | UsageGroupBy::Composite) {
            for m in &fact.served_models {
                if !row.served_models.contains(m) {
                    row.served_models.push(m.clone());
                    row.served_models.sort();
                }
            }
        }
        entry.0 = row;
    }

    let mut rows = grouped
        .into_values()
        .map(|(mut row, acc)| {
            row.input_tokens = acc.input_tokens;
            row.output_tokens = acc.output_tokens;
            row.cached_tokens = acc.cached_tokens;
            row.cache_write_tokens = acc.cache_write_tokens;
            row.runs = acc.run_ids.len() as u64;
            row.cost_usd = acc.cost.cost_usd();
            row.cost_partial = acc.cost.partial();
            row
        })
        .collect::<Vec<_>>();

    rows.sort_by(|a, b| compare_breakdown_rows(a, b, group_by));
    rows
}

fn row_template(group_by: UsageGroupBy, fact: &UsageFact) -> UsageBreakdownRow {
    let day = fact.started_at.format("%Y-%m-%d").to_string();
    match group_by {
        UsageGroupBy::Composite => UsageBreakdownRow {
            group: format!("{} / {} / {}", fact.provider, fact.model, fact.agent),
            provider: Some(fact.provider.clone()),
            model: Some(fact.model.clone()),
            agent: Some(fact.agent.clone()),
            workflow: None,
            repo: None,
            day: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            runs: 0,
            cost_usd: None,
            cost_partial: false,
            served_models: Vec::new(),
        },
        UsageGroupBy::Provider => UsageBreakdownRow {
            group: fact.provider.clone(),
            provider: Some(fact.provider.clone()),
            model: None,
            agent: None,
            workflow: None,
            repo: None,
            day: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            runs: 0,
            cost_usd: None,
            cost_partial: false,
            served_models: Vec::new(),
        },
        UsageGroupBy::Model => UsageBreakdownRow {
            group: fact.model.clone(),
            provider: None,
            model: Some(fact.model.clone()),
            agent: None,
            workflow: None,
            repo: None,
            day: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            runs: 0,
            cost_usd: None,
            cost_partial: false,
            served_models: Vec::new(),
        },
        UsageGroupBy::Agent => UsageBreakdownRow {
            group: fact.agent.clone(),
            provider: None,
            model: None,
            agent: Some(fact.agent.clone()),
            workflow: None,
            repo: None,
            day: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            runs: 0,
            cost_usd: None,
            cost_partial: false,
            served_models: Vec::new(),
        },
        UsageGroupBy::Workflow => UsageBreakdownRow {
            group: fact
                .workflow_name
                .clone()
                .unwrap_or_else(|| "standalone".into()),
            provider: None,
            model: None,
            agent: None,
            workflow: fact.workflow_name.clone().or(Some("standalone".into())),
            repo: None,
            day: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            runs: 0,
            cost_usd: None,
            cost_partial: false,
            served_models: Vec::new(),
        },
        UsageGroupBy::Repo => UsageBreakdownRow {
            group: fact.repo_ref.clone().unwrap_or_else(|| "standalone".into()),
            provider: None,
            model: None,
            agent: None,
            workflow: None,
            repo: fact.repo_ref.clone().or(Some("standalone".into())),
            day: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            runs: 0,
            cost_usd: None,
            cost_partial: false,
            served_models: Vec::new(),
        },
        UsageGroupBy::Day => UsageBreakdownRow {
            group: day.clone(),
            provider: None,
            model: None,
            agent: None,
            workflow: None,
            repo: None,
            day: Some(day),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            runs: 0,
            cost_usd: None,
            cost_partial: false,
            served_models: Vec::new(),
        },
    }
}

fn compare_breakdown_rows(
    a: &UsageBreakdownRow,
    b: &UsageBreakdownRow,
    group_by: UsageGroupBy,
) -> std::cmp::Ordering {
    if group_by == UsageGroupBy::Day {
        return b.day.cmp(&a.day);
    }
    compare_cost_then_tokens(a.cost_usd, b.cost_usd, a.total_tokens(), b.total_tokens())
        .then_with(|| a.group.cmp(&b.group))
}

fn build_run_rows(
    dataset: &UsageDataset,
    pricing: &rupu_config::PricingConfig,
    top_cost: Option<usize>,
) -> Vec<UsageRunRow> {
    let mut cost_by_run: BTreeMap<&str, CostTally> = BTreeMap::new();
    for fact in &dataset.facts {
        cost_by_run
            .entry(fact.run_id.as_str())
            .or_default()
            .add(cost_for_fact(fact, pricing));
    }

    let mut rows = dataset
        .runs
        .iter()
        .map(|run| {
            let cost = cost_by_run
                .get(run.run_id.as_str())
                .cloned()
                .unwrap_or_default();
            UsageRunRow {
                started_at: run.started_at,
                run_id: run.run_id.clone(),
                source: match run.source {
                    crate::cmd::usage_report::UsageSource::StandaloneRun => "standalone_run",
                    crate::cmd::usage_report::UsageSource::WorkflowRun => "workflow_run",
                }
                .into(),
                status: run.status.clone(),
                workflow: run.workflow_name.clone(),
                repo: run.repo_ref.clone(),
                issue: run.issue_ref.clone(),
                worker: run.worker_id.clone(),
                backend: run.backend_id.clone(),
                trigger: run.trigger_source.clone(),
                providers: join_values(&run.providers),
                models: join_values(&run.models),
                agents: join_values(&run.agents),
                input_tokens: run.input_tokens,
                output_tokens: run.output_tokens,
                cached_tokens: run.cached_tokens,
                cache_write_tokens: run.cache_write_tokens,
                cost_usd: cost.cost_usd(),
                cost_partial: cost.partial(),
            }
        })
        .collect::<Vec<_>>();

    if let Some(limit) = top_cost {
        rows.sort_by(|a, b| {
            compare_cost_then_tokens(a.cost_usd, b.cost_usd, a.total_tokens(), b.total_tokens())
                .then_with(|| b.started_at.cmp(&a.started_at))
        });
        rows.truncate(limit);
    } else {
        rows.sort_by_key(|row| std::cmp::Reverse(row.started_at));
    }

    rows
}

fn join_values(values: &[String]) -> String {
    if values.is_empty() {
        "—".into()
    } else {
        values.join(",")
    }
}

/// The fact's list-price estimate, through the one row pricing the CP uses
/// too (`price_row`: each call at its own long-context tier).
fn cost_for_fact(
    fact: &UsageFact,
    pricing: &rupu_config::PricingConfig,
) -> Option<rupu_config::PricedCost> {
    rupu_orchestrator::usage_summary::price_row(pricing, &fact.row)
}

fn compare_cost_then_tokens(
    left_cost: Option<f64>,
    right_cost: Option<f64>,
    left_tokens: u64,
    right_tokens: u64,
) -> std::cmp::Ordering {
    right_cost
        .partial_cmp(&left_cost)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| right_tokens.cmp(&left_tokens))
}

fn rows_to_breakdown_csv_rows(rows: &[UsageBreakdownRow]) -> Vec<UsageBreakdownCsvRow> {
    rows.iter()
        .map(|row| UsageBreakdownCsvRow {
            group: row.group.clone(),
            provider: row.provider.clone().unwrap_or_default(),
            model: row.model.clone().unwrap_or_default(),
            agent: row.agent.clone().unwrap_or_default(),
            workflow: row.workflow.clone().unwrap_or_default(),
            repo: row.repo.clone().unwrap_or_default(),
            day: row.day.clone().unwrap_or_default(),
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cached_tokens: row.cached_tokens,
            runs: row.runs,
            cost_usd: row
                .cost_usd
                .map(|value| format!("{value:.4}"))
                .unwrap_or_default(),
            cost_partial: row.cost_partial,
        })
        .collect()
}

fn rows_to_run_csv_rows(rows: &[UsageRunRow]) -> Vec<UsageRunCsvRow> {
    rows.iter()
        .map(|row| UsageRunCsvRow {
            started_at: row.started_at,
            run_id: row.run_id.clone(),
            source: row.source.clone(),
            status: row.status.clone(),
            workflow: row.workflow.clone().unwrap_or_default(),
            repo: row.repo.clone().unwrap_or_default(),
            issue: row.issue.clone().unwrap_or_default(),
            worker: row.worker.clone().unwrap_or_default(),
            backend: row.backend.clone().unwrap_or_default(),
            trigger: row.trigger.clone().unwrap_or_default(),
            providers: row.providers.clone(),
            models: row.models.clone(),
            agents: row.agents.clone(),
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cached_tokens: row.cached_tokens,
            cost_usd: row
                .cost_usd
                .map(|value| format!("{value:.4}"))
                .unwrap_or_default(),
            cost_partial: row.cost_partial,
        })
        .collect()
}

fn print_breakdown_table(report: &UsageBreakdownReport, prefs: &crate::cmd::ui::UiPrefs) {
    if report.rows.is_empty() {
        println!("(no runs match — try `--since 30d` to widen the window)");
        return;
    }
    print_summary_table(&report.window, &report.summary, prefs);
    println!("{}", render_breakdown_table(report, prefs));
    print_cost_note(
        report.summary.total_cost_usd.is_none(),
        report.summary.cost_partial,
    );
}

/// Build `usage`'s main breakdown table, including the TOTAL footer
/// row. Split out of `print_breakdown_table` so it can be asserted
/// directly instead of through captured stdout, following
/// `render_session_list_table`'s shape.
///
/// The numeric columns (INPUT/OUTPUT/CACHED/RUNS/COST) sit at
/// different indices depending on `group_by`: `Composite` has three
/// leading identifier columns (PROVIDER/MODEL/AGENT) before them,
/// every other grouping has one (the group label). The footer row is
/// built with the same column count, so `align_numeric` applies to it
/// too — that's what keeps it aligned with the data rows above it.
fn render_breakdown_table(
    report: &UsageBreakdownReport,
    prefs: &crate::cmd::ui::UiPrefs,
) -> String {
    let mut table = crate::output::tables::new_table();
    match report.group_by {
        UsageGroupBy::Composite => table.set_header(vec![
            "PROVIDER",
            "MODEL",
            "AGENT",
            "INPUT",
            "OUTPUT",
            "CACHED",
            "RUNS",
            "COST (USD)",
        ]),
        UsageGroupBy::Provider => table.set_header(vec![
            "PROVIDER",
            "INPUT",
            "OUTPUT",
            "CACHED",
            "RUNS",
            "COST (USD)",
        ]),
        UsageGroupBy::Model => table.set_header(vec![
            "MODEL",
            "INPUT",
            "OUTPUT",
            "CACHED",
            "RUNS",
            "COST (USD)",
        ]),
        UsageGroupBy::Agent => table.set_header(vec![
            "AGENT",
            "INPUT",
            "OUTPUT",
            "CACHED",
            "RUNS",
            "COST (USD)",
        ]),
        UsageGroupBy::Workflow => table.set_header(vec![
            "WORKFLOW",
            "INPUT",
            "OUTPUT",
            "CACHED",
            "RUNS",
            "COST (USD)",
        ]),
        UsageGroupBy::Repo => table.set_header(vec![
            "REPO",
            "INPUT",
            "OUTPUT",
            "CACHED",
            "RUNS",
            "COST (USD)",
        ]),
        UsageGroupBy::Day => table.set_header(vec![
            "DAY",
            "INPUT",
            "OUTPUT",
            "CACHED",
            "RUNS",
            "COST (USD)",
        ]),
    };

    for row in &report.rows {
        let cost_cell = cost_cell(row.cost_usd, row.cost_partial, prefs);
        match report.group_by {
            UsageGroupBy::Composite => table.add_row(vec![
                Cell::new(row.provider.as_deref().unwrap_or("—")),
                Cell::new(row.model.as_deref().unwrap_or("—")),
                Cell::new(row.agent.as_deref().unwrap_or("—")),
                Cell::new(format_count(row.input_tokens)),
                Cell::new(format_count(row.output_tokens)),
                Cell::new(format_count(row.cached_tokens)),
                Cell::new(row.runs.to_string()),
                cost_cell,
            ]),
            _ => table.add_row(vec![
                Cell::new(&row.group),
                Cell::new(format_count(row.input_tokens)),
                Cell::new(format_count(row.output_tokens)),
                Cell::new(format_count(row.cached_tokens)),
                Cell::new(row.runs.to_string()),
                cost_cell,
            ]),
        };
    }

    table.add_row(match report.group_by {
        UsageGroupBy::Composite => vec![
            Cell::new("TOTAL"),
            Cell::new(""),
            Cell::new(""),
            Cell::new(format_count(report.summary.total_input_tokens)),
            Cell::new(format_count(report.summary.total_output_tokens)),
            Cell::new(format_count(report.summary.total_cached_tokens)),
            Cell::new(report.summary.total_runs.to_string()),
            cost_cell(
                report.summary.total_cost_usd,
                report.summary.cost_partial,
                prefs,
            ),
        ],
        _ => vec![
            Cell::new("TOTAL"),
            Cell::new(format_count(report.summary.total_input_tokens)),
            Cell::new(format_count(report.summary.total_output_tokens)),
            Cell::new(format_count(report.summary.total_cached_tokens)),
            Cell::new(report.summary.total_runs.to_string()),
            cost_cell(
                report.summary.total_cost_usd,
                report.summary.cost_partial,
                prefs,
            ),
        ],
    });

    let numeric_cols: &[usize] = match report.group_by {
        UsageGroupBy::Composite => &[3, 4, 5, 6, 7],
        _ => &[1, 2, 3, 4, 5],
    };
    crate::output::tables::align_numeric(&mut table, numeric_cols);
    table.to_string()
}

fn print_run_table(report: &UsageRunsReport, prefs: &crate::cmd::ui::UiPrefs) {
    if report.rows.is_empty() {
        println!("(no runs match — try `--since 30d` to widen the window)");
        return;
    }
    print_summary_table(&report.window, &report.summary, prefs);
    println!("{}", render_run_table(report, prefs, Utc::now()));
    let no_pricing = report.summary.total_cost_usd.is_none();
    print_cost_note(no_pricing, report.summary.cost_partial);
}

/// Build `usage runs`' table: compact `RUN_ID` (display-only — no
/// `usage` subcommand accepts a run id back as an argument, so unlike
/// `coverage runs` there is no resolver to wire first), relative
/// `STARTED_AT`, and right-aligned token/cost columns. Split out of
/// `print_run_table` so it can be asserted directly instead of through
/// captured stdout.
///
/// `STATUS` already goes through `status_cell`, untouched by this
/// plan. `now` is a parameter for deterministic tests; the caller
/// passes `Utc::now()`.
fn render_run_table(
    report: &UsageRunsReport,
    prefs: &crate::cmd::ui::UiPrefs,
    now: DateTime<Utc>,
) -> String {
    let mut table = crate::output::tables::new_table();
    table.set_header(vec![
        "STARTED_AT",
        "RUN_ID",
        "STATUS",
        "WORKFLOW",
        "REPO",
        "ISSUE",
        "WORKER",
        "BACKEND",
        "TRIGGER",
        "PROVIDERS",
        "MODELS",
        "AGENTS",
        "INPUT",
        "OUTPUT",
        "CACHED",
        "COST (USD)",
    ]);
    for row in &report.rows {
        table.add_row(vec![
            Cell::new(crate::output::fmt::relative_time(row.started_at, now)),
            Cell::new(crate::output::ids::compact_id(&row.run_id)),
            crate::output::tables::status_cell(&row.status, prefs),
            Cell::new(row.workflow.as_deref().unwrap_or("—")),
            Cell::new(row.repo.as_deref().unwrap_or("—")),
            Cell::new(row.issue.as_deref().unwrap_or("—")),
            Cell::new(row.worker.as_deref().unwrap_or("—")),
            Cell::new(row.backend.as_deref().unwrap_or("—")),
            Cell::new(row.trigger.as_deref().unwrap_or("—")),
            Cell::new(&row.providers),
            Cell::new(&row.models),
            Cell::new(&row.agents),
            Cell::new(format_count(row.input_tokens)),
            Cell::new(format_count(row.output_tokens)),
            Cell::new(format_count(row.cached_tokens)),
            cost_cell(row.cost_usd, row.cost_partial, prefs),
        ]);
    }
    crate::output::tables::align_numeric(&mut table, &[12, 13, 14, 15]);
    table.to_string()
}

fn print_backfill_table(report: &UsageBackfillReport, _prefs: &crate::cmd::ui::UiPrefs) {
    let mut table = crate::output::tables::new_table();
    table.set_header(vec!["METRIC", "VALUE"]);
    table.add_row(vec![
        Cell::new("Force"),
        Cell::new(report.force.to_string()),
    ]);
    table.add_row(vec![
        Cell::new("Scanned"),
        Cell::new(report.summary.scanned.to_string()),
    ]);
    table.add_row(vec![
        Cell::new("Backfilled"),
        Cell::new(report.summary.backfilled.to_string()),
    ]);
    table.add_row(vec![
        Cell::new("Existing Sidecars"),
        Cell::new(report.summary.existing_sidecars.to_string()),
    ]);
    table.add_row(vec![
        Cell::new("Workflow Transcripts"),
        Cell::new(report.summary.referenced_workflow_transcripts.to_string()),
    ]);
    table.add_row(vec![
        Cell::new("Unresolved Workspace"),
        Cell::new(report.summary.unresolved_workspace.to_string()),
    ]);
    table.add_row(vec![
        Cell::new("Unreadable"),
        Cell::new(report.summary.unreadable_transcripts.to_string()),
    ]);
    println!("{table}");
}

fn print_summary_table(
    window: &UsageWindowOutput,
    summary: &UsageSummary,
    prefs: &crate::cmd::ui::UiPrefs,
) {
    let mut table = crate::output::tables::new_table();
    table.set_header(vec!["METRIC", "VALUE"]);
    table.add_row(vec![Cell::new("Window"), Cell::new(&window.label)]);
    table.add_row(vec![
        Cell::new("Runs"),
        Cell::new(summary.total_runs.to_string()),
    ]);
    table.add_row(vec![
        Cell::new("Input Tokens"),
        Cell::new(format_count(summary.total_input_tokens)),
    ]);
    table.add_row(vec![
        Cell::new("Output Tokens"),
        Cell::new(format_count(summary.total_output_tokens)),
    ]);
    table.add_row(vec![
        Cell::new("Cached Tokens"),
        Cell::new(format_count(summary.total_cached_tokens)),
    ]);
    table.add_row(vec![
        Cell::new("Total Tokens"),
        Cell::new(format_count(summary.total_tokens)),
    ]);
    table.add_row(vec![
        Cell::new("Total Cost"),
        cost_cell(summary.total_cost_usd, summary.cost_partial, prefs),
    ]);
    table.add_row(vec![
        Cell::new("Top Providers"),
        Cell::new(format_top_entries(&summary.top_providers)),
    ]);
    table.add_row(vec![
        Cell::new("Top Models"),
        Cell::new(format_top_entries(&summary.top_models)),
    ]);
    table.add_row(vec![
        Cell::new("Top Agents"),
        Cell::new(format_top_entries(&summary.top_agents)),
    ]);
    println!("{table}");
}

fn print_cost_note(no_pricing: bool, partial_cost: bool) {
    if no_pricing {
        println!(
            "(no pricing data — add `[pricing.<provider>.\"<model>\"]` or `[pricing.agents.<agent>]` to your config.toml to enable cost)",
        );
    } else if partial_cost {
        println!("(costs are list-price estimates; `*` marks a cost that is partial — some usage has no price — or inexact, e.g. unreported cache writes)");
    }
}

fn format_top_entries(entries: &[UsageTopEntry]) -> String {
    if entries.is_empty() {
        return "—".into();
    }
    entries
        .iter()
        .map(|entry| {
            let cost = format_cost(entry.cost_usd, entry.cost_partial);
            format!(
                "{} ({cost}, {} tok)",
                entry.key,
                format_count(entry.total_tokens)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_window_label(window: ResolvedWindow) -> String {
    if window.default_last_30d {
        return "last 30d".into();
    }
    match (window.since, window.until) {
        (Some(since), Some(until)) => {
            format!("{} .. {}", format_timestamp(since), format_timestamp(until))
        }
        (Some(since), None) => format!("since {}", format_timestamp(since)),
        (None, Some(until)) => format!("until {}", format_timestamp(until)),
        (None, None) => "all time".into(),
    }
}

fn format_timestamp(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%d %H:%MZ").to_string()
}

fn cost_cell(cost_usd: Option<f64>, partial: bool, prefs: &crate::cmd::ui::UiPrefs) -> Cell {
    match cost_usd {
        Some(value) => Cell::new(format!("${value:.4}{}", if partial { "*" } else { "" })),
        None => {
            if prefs.use_color() {
                Cell::new("\x1b[2m—\x1b[0m")
            } else {
                Cell::new("—")
            }
        }
    }
}

fn format_cost(cost_usd: Option<f64>, partial: bool) -> String {
    match cost_usd {
        Some(value) => format!("${value:.4}{}", if partial { "*" } else { "" }),
        None => "—".into(),
    }
}

fn format_count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

impl UsageBreakdownRow {
    fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

impl UsageRunRow {
    fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_time_arg_accepts_rfc3339() {
        let ts = parse_time_arg("2026-05-01T00:00:00Z").unwrap();
        assert_eq!(ts.timestamp(), 1777593600);
    }

    #[test]
    fn parse_time_arg_accepts_relative_shorthand() {
        let ts = parse_time_arg("1h").unwrap();
        let expected = Utc::now() - chrono::Duration::hours(1);
        let drift = (ts - expected).num_seconds().abs();
        assert!(drift < 5, "drift too large: {drift}s");
    }

    #[test]
    fn parse_time_arg_rejects_bare_number() {
        assert!(parse_time_arg("7").is_err());
    }

    #[test]
    fn parse_time_arg_rejects_unknown_unit() {
        assert!(parse_time_arg("7y").is_err());
    }

    #[test]
    fn resolve_window_defaults_to_last_30d() {
        let window = resolve_window(&UsageScopeArgs::default()).unwrap();
        assert!(window.default_last_30d);
        assert!(window.since.is_some());
        assert!(window.until.is_none());
    }

    // ── Task 5: `usage` breakdown and runs readability ──────────────────

    fn prefs_no_color() -> crate::cmd::ui::UiPrefs {
        crate::cmd::ui::UiPrefs {
            color: crate::cmd::ui::ColorMode::Never,
            theme: "base16-ocean.dark".into(),
            palette_theme: "rupu-dark".into(),
            palette: crate::output::palette::UiPaletteTheme::default(),
            live_view: crate::cmd::ui::LiveViewMode::Focused,
            pager: crate::cmd::ui::PagerMode::Never,
            absolute: false,
            all_columns: false,
        }
    }

    fn sample_window() -> UsageWindowOutput {
        UsageWindowOutput {
            since: None,
            until: None,
            default_last_30d: true,
            label: "last 30d".to_string(),
        }
    }

    fn sample_summary() -> UsageSummary {
        UsageSummary {
            total_input_tokens: 1_234_567,
            total_output_tokens: 42,
            total_cached_tokens: 0,
            total_cache_write_tokens: 0,
            total_tokens: 1_234_609,
            total_runs: 2,
            total_cost_usd: Some(12_345.678_9),
            cost_partial: false,
            top_providers: vec![],
            top_models: vec![],
            top_agents: vec![],
        }
    }

    fn breakdown_row(group: &str, input_tokens: u64, cost_usd: f64) -> UsageBreakdownRow {
        UsageBreakdownRow {
            group: group.to_string(),
            provider: Some("anthropic".to_string()),
            model: Some("claude-opus".to_string()),
            agent: Some("reviewer".to_string()),
            workflow: None,
            repo: None,
            day: None,
            input_tokens,
            output_tokens: 5,
            cached_tokens: 0,
            cache_write_tokens: 0,
            runs: 1,
            cost_usd: Some(cost_usd),
            cost_partial: false,
            served_models: Vec::new(),
        }
    }

    fn breakdown_report(group_by: UsageGroupBy) -> UsageBreakdownReport {
        UsageBreakdownReport {
            kind: "usage_breakdown",
            version: 1,
            window: sample_window(),
            filters: UsageFiltersOutput::from_scope(&UsageScopeArgs::default(), None, false),
            group_by,
            summary: sample_summary(),
            rows: vec![
                breakdown_row("a", 7, 3.4),
                breakdown_row("b", 1_234_567, 12_345.678_9),
            ],
        }
    }

    #[test]
    fn breakdown_table_composite_right_aligns_numeric_columns_including_the_footer() {
        // COST is the rightmost column in both layouts, so
        // `trim_end().ends_with(...)` can't distinguish aligned from
        // unaligned (trimming eats the very padding alignment moves —
        // see the equivalent coverage.rs regression this mirrors).
        // Right-alignment pads the shorter value on the LEFT, so every
        // row — including the TOTAL footer — ends in exactly one
        // trailing space (comfy-table's fixed column margin);
        // left-alignment would leave a variable-width gap instead.
        let report = breakdown_report(UsageGroupBy::Composite);
        let prefs = prefs_no_color();
        let out = render_breakdown_table(&report, &prefs);
        let mut checked = 0;
        for line in out.lines().filter(|l| !l.trim().is_empty()) {
            if line.contains('─') {
                continue; // header rule
            }
            let trailing = line.len() - line.trim_end().len();
            assert_eq!(
                trailing, 1,
                "expected exactly one trailing space (right-aligned COST column): {line:?}"
            );
            checked += 1;
        }
        // header + 2 data rows + TOTAL footer
        assert_eq!(
            checked, 4,
            "expected to inspect every row including the footer"
        );
    }

    #[test]
    fn breakdown_table_non_composite_group_by_right_aligns_numeric_columns() {
        let report = breakdown_report(UsageGroupBy::Provider);
        let prefs = prefs_no_color();
        let out = render_breakdown_table(&report, &prefs);
        for line in out
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.contains('─'))
        {
            let trailing = line.len() - line.trim_end().len();
            assert_eq!(
                trailing, 1,
                "expected exactly one trailing space (right-aligned COST column): {line:?}"
            );
        }
    }

    fn sample_run_row(run_id: &str, started_secs: i64, input_tokens: u64) -> UsageRunRow {
        UsageRunRow {
            started_at: DateTime::<Utc>::from_timestamp(started_secs, 0).unwrap(),
            run_id: run_id.to_string(),
            source: "standalone_run".to_string(),
            status: "completed".to_string(),
            workflow: None,
            repo: None,
            issue: None,
            worker: None,
            backend: None,
            trigger: None,
            providers: "anthropic".to_string(),
            models: "claude-opus".to_string(),
            agents: "reviewer".to_string(),
            input_tokens,
            output_tokens: 5,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: Some(3.4),
            cost_partial: false,
        }
    }

    fn run_report(rows: Vec<UsageRunRow>) -> UsageRunsReport {
        UsageRunsReport {
            kind: "usage_runs",
            version: 1,
            window: sample_window(),
            filters: UsageFiltersOutput::from_scope(&UsageScopeArgs::default(), None, false),
            summary: sample_summary(),
            rows,
        }
    }

    #[test]
    fn run_table_compacts_the_run_id_and_the_full_id_is_absent() {
        let rows = vec![sample_run_row("run_01KRM1CVRC2A9XZ0CY33RN5R0S", 1_000, 7)];
        let report = run_report(rows);
        let prefs = prefs_no_color();
        let out = render_run_table(&report, &prefs, Utc::now());
        assert!(
            !out.contains(&report.rows[0].run_id),
            "full run id leaked into the table: {out}"
        );
        assert!(
            out.contains(&crate::output::ids::compact_id(&report.rows[0].run_id)),
            "compact run id missing: {out}"
        );
    }

    #[test]
    fn run_table_renders_started_at_as_relative_time() {
        let rows = vec![sample_run_row("run_short", 1_000, 7)];
        let report = run_report(rows);
        let prefs = prefs_no_color();
        let now = report.rows[0].started_at + chrono::Duration::hours(2);
        let out = render_run_table(&report, &prefs, now);
        assert!(out.contains("2h ago"), "no relative time rendered: {out}");
        assert!(
            !out.contains("1970-01-01"),
            "leaked the old absolute STARTED_AT format: {out}"
        );
    }

    #[test]
    fn run_table_right_aligns_token_and_cost_columns() {
        // COST is the rightmost column, so — as with the breakdown
        // table above — alignment is verified via trailing whitespace,
        // not `ends_with`.
        let rows = vec![
            sample_run_row("run_a", 1_000, 7),
            sample_run_row("run_b", 2_000, 1_234_567),
        ];
        let report = run_report(rows);
        let prefs = prefs_no_color();
        let out = render_run_table(&report, &prefs, Utc::now());
        for line in out
            .lines()
            .filter(|l| l.contains("run_a") || l.contains("run_b"))
        {
            let trailing = line.len() - line.trim_end().len();
            assert_eq!(
                trailing, 1,
                "expected exactly one trailing space (right-aligned COST column): {line:?}"
            );
        }
    }

    #[test]
    fn run_table_status_cell_untouched() {
        // Guard against accidentally changing STATUS rendering while
        // touching everything around it — this plan explicitly leaves
        // `status_cell` alone.
        let rows = vec![sample_run_row("run_a", 1_000, 7)];
        let report = run_report(rows);
        let prefs = prefs_no_color();
        let out = render_run_table(&report, &prefs, Utc::now());
        assert!(out.contains("completed"));
    }
}
