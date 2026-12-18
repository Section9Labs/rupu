//! A run's priced usage: the fold [`crate::usage_index`] keeps, summed and
//! priced. **A run's usage is ledger-first** (spec 2026-09-29 §4): the sum of
//! its usage-ledger rows (`<runs>/<id>/usage.jsonl`, one row per LLM call
//! made anywhere in the run, dispatch children included), plus — for every
//! known transcript (step results ∪ live events ∪ dispatched sub-runs) that
//! has no ledger row — a fold of that transcript file, resolved through the
//! host mirror rules ([`crate::transcript_paths`]). A transcript that should
//! exist but can't be read anywhere marks the result `partial`.
//!
//! [`run_usage`] / [`transcripts_usage`] are the index's entry points, and
//! [`summarize_run`] / [`run_metrics`] / [`run_transcript_paths`] are built
//! on it. The control plane (`rupu_cp::usage`, which adds its async and
//! per-customer pricing helpers on top) and the autoflow views
//! (`rupu_autoflow`) read the same process-wide index through here.
//!
//! Pricing is `rupu_config::pricing` (USD price lookup +
//! `ModelPricing::cost_bucket`, through [`price_row`]), applied here, never
//! stored. Built-in prices are dated: each row's calls were sorted into
//! price periods by when they were made (a ledger row's `at`, a transcript
//! `Usage` event's `RunStart.started_at`), and [`price_row`] prices each
//! period at the price of its date. Cost is a list-price estimate: when a
//! model has no resolvable price we report tokens with `priced = false` and
//! never fabricate a dollar figure.

use crate::runs::RunStore;
use crate::usage_index::{RunUsage, UsageIndex};
use chrono::{DateTime, NaiveDate, Utc};
use rupu_config::{CallTokens, PricedCost, PricingConfig, TieredBucket};
use rupu_transcript::{TierTokens, UsageRow};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Token + cost summary for a run, or any rollup of runs.
///
/// `Deserialize` is derived so `/api/usage`'s host fan-out can parse a
/// remote CP's `summary` field straight off the wire and fold it into
/// [`rollup`] alongside the local summary — the same struct is both the
/// producer's and the aggregator's type, so there is no separate wire DTO to
/// drift out of sync.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Cache reads — a subset of `input_tokens`.
    pub cached_tokens: u64,
    /// Cache writes — a subset of `input_tokens`, like `cached_tokens`.
    /// Defaulted so a remote CP that predates it still parses.
    #[serde(default)]
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    /// `None` when no contributing row was priced. Otherwise the sum of the
    /// priced rows' cost (a partial total when `priced == false`).
    pub cost_usd: Option<f64>,
    /// `false` when at least one contributing model lacked a price, or a
    /// contribution could not be priced exactly (see [`price_row`]): the
    /// cost is then a partial estimate.
    pub priced: bool,
    /// Distinct runs contributing (for rollups).
    pub runs: u64,
    /// `true` when a transcript that should exist could not be read anywhere
    /// (a finished step's file is gone, or a mirrored run's transcript never
    /// arrived), so the totals are a lower bound. ORed by [`rollup`].
    #[serde(default)]
    pub partial: bool,
    /// Set when some contributing work was priced at the GLOBAL rates because
    /// its customer's config layer does not resolve (a malformed
    /// `customers/<slug>/config.toml`): the cost may be wrong, and this says
    /// why (naming the customer). Distinct from `partial`, which is about
    /// missing token counts. Folded by [`rollup`] (the first one wins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_error: Option<String>,
}

/// A fold row as the bucket [`rupu_config::ModelPricing::cost_bucket`]
/// prices: its totals, its long-context share and what that was classified
/// with.
pub fn tiered_bucket(row: &UsageRow) -> TieredBucket {
    let tokens = |input, output, cached, cache_write, cache_write_long| CallTokens {
        input,
        output,
        cached,
        cache_write,
        cache_write_long,
    };
    let l = &row.long_context;
    TieredBucket {
        all: tokens(
            row.input_tokens,
            row.output_tokens,
            row.cached_tokens,
            row.cache_write_tokens,
            row.cache_write_long_tokens,
        ),
        long: tokens(
            l.input,
            l.output,
            l.cached,
            l.cache_write,
            l.cache_write_long,
        ),
        boundary: row.long_context_boundary,
        // A row built from stored totals carries no per-call size.
        max_call_input: (row.max_call_input > 0 || row.input_tokens == 0)
            .then_some(row.max_call_input),
        cache_write_unreported_calls: row.cache_write_unreported_calls,
    }
}

/// The date [`price_row`] prices a row's undated calls at: before every
/// dated built-in price, so the model's undated one.
const UNDATED: NaiveDate = NaiveDate::MIN;

fn call_tokens(t: &TierTokens) -> CallTokens {
    CallTokens {
        input: t.input,
        output: t.output,
        cached: t.cached,
        cache_write: t.cache_write,
        cache_write_long: t.cache_write_long,
    }
}

/// Price one fold row — THE row pricing every usage report goes through
/// (CLI and CP alike), so they can't disagree. Each of the row's calls is
/// priced at the tier its own input put it in, and at the price in effect
/// on the date it was made: each of the row's
/// [`price_periods`](UsageRow::price_periods) at the dated built-in price
/// that started it, the rest at the model's undated price (a
/// user-configured price is undated, so it prices them all alike). `None` =
/// no price resolves for the row's `(provider, model, agent)`; `partial` =
/// priced, but not exactly (a long-context boundary that differs from the
/// built-in one, an unreported cache-write count on a model that bills
/// writes).
pub fn price_row(pricing: &PricingConfig, row: &UsageRow) -> Option<PricedCost> {
    let price_on = |on: NaiveDate| {
        rupu_config::pricing::lookup_at(pricing, &row.provider, &row.model, &row.agent, on)
    };
    let mut undated = tiered_bucket(row);
    if row.price_periods.is_empty() {
        return price_on(UNDATED).map(|price| price.cost_bucket(&undated));
    }
    let mut total = PricedCost::default();
    for share in &row.price_periods {
        let bucket = TieredBucket {
            all: call_tokens(&share.tokens),
            long: call_tokens(&share.long),
            boundary: row.long_context_boundary,
            max_call_input: (share.max_call_input > 0 || share.tokens.input == 0)
                .then_some(share.max_call_input),
            cache_write_unreported_calls: share.cache_write_unreported_calls,
        };
        undated.all = undated.all.minus(&bucket.all);
        undated.long = undated.long.minus(&bucket.long);
        let unreported = &mut undated.cache_write_unreported_calls;
        *unreported = unreported.saturating_sub(bucket.cache_write_unreported_calls);
        let cost = price_on(share.from)?.cost_bucket(&bucket);
        total.usd += cost.usd;
        total.partial |= cost.partial;
    }
    // What no period holds: the calls made before any dated price of the
    // model. Its largest call is only known for the row as a whole.
    if !undated.all.is_zero() || undated.cache_write_unreported_calls > 0 {
        let cost = price_on(UNDATED)?.cost_bucket(&undated);
        total.usd += cost.usd;
        total.partial |= cost.partial;
    }
    Some(total)
}

/// A row built from stored totals (no per-call record), dated as if every
/// call in it was made at `at`: put in the built-in price period of that
/// date ([`UsageRow::date_all`]), so [`price_row`] prices it at the price of
/// that day. For callers whose only usage record is a sum with one time.
pub fn dated_totals(mut row: UsageRow, at: DateTime<Utc>) -> UsageRow {
    let on = at.date_naive();
    let period = rupu_config::pricing::price_period(&row.provider, &row.model, on);
    row.date_all(period);
    row
}

/// Fold token rows into a single summary, pricing each row.
pub fn summarize(rows: &[UsageRow], pricing: &PricingConfig) -> UsageSummary {
    let mut out = UsageSummary {
        priced: true,
        ..UsageSummary::default()
    };
    let mut any_priced = false;
    let mut cost_acc = 0.0_f64;
    for row in rows {
        out.input_tokens += row.input_tokens;
        out.output_tokens += row.output_tokens;
        out.cached_tokens += row.cached_tokens;
        out.cache_write_tokens += row.cache_write_tokens;
        out.runs += row.runs;
        match price_row(pricing, row) {
            Some(cost) => {
                any_priced = true;
                cost_acc += cost.usd;
                if cost.partial {
                    out.priced = false;
                }
            }
            None => out.priced = false,
        }
    }
    out.total_tokens = out.input_tokens + out.output_tokens;
    out.cost_usd = if any_priced { Some(cost_acc) } else { None };
    out
}

/// A run's usage — the one definition (ledger-first, fallback over known
/// transcripts without ledger rows). Incremental and cached process-wide in
/// [`UsageIndex::global`].
pub fn run_usage(store: &RunStore, run_id: &str) -> Arc<RunUsage> {
    UsageIndex::global().run_usage(store, run_id)
}

/// Usage of explicit transcript files (standalone runs, session turns),
/// each labelled by the caller, through the same per-file fold cache.
pub fn transcripts_usage(labeled: &[(String, PathBuf)]) -> Arc<RunUsage> {
    UsageIndex::global().transcripts_usage(labeled)
}

/// An empty result that says it is incomplete — what a failed fold reports.
pub fn unknown_usage() -> Arc<RunUsage> {
    Arc::new(RunUsage {
        partial: true,
        ..RunUsage::default()
    })
}

/// Price a [`RunUsage`]; carries its `partial` flag through.
pub fn summarize_run_usage(u: &RunUsage, pricing: &PricingConfig) -> UsageSummary {
    let mut s = summarize(&u.rows, pricing);
    s.partial = u.partial;
    s
}

/// All transcript paths a run produced, resolved to the file that serves
/// each one on this coordinator: the run's known transcripts (step results,
/// live events, dispatched sub-runs) plus every usage-ledger row's
/// transcript that exists. A recorded path that does not exist locally is
/// mapped to the executing host's mirror cache (`worker_id`,
/// `crate::transcript_paths::cache_path`) or the agent mirror path when that
/// file exists; otherwise the recorded path is kept unchanged (callers
/// tolerate unreadable paths, so a still-open or never-mirrored transcript
/// degrades to "no rows" rather than an error).
///
/// This is the K-resolution helper of [`crate::usage_index`]; usage totals
/// should come from [`run_usage`], not from re-aggregating these paths.
pub fn run_transcript_paths(store: &RunStore, run_id: &str) -> Vec<PathBuf> {
    UsageIndex::global().resolved_transcripts(store, run_id)
}

/// Token + cost summary for a single run.
pub fn summarize_run(store: &RunStore, run_id: &str, pricing: &PricingConfig) -> UsageSummary {
    summarize_run_usage(&run_usage(store, run_id), pricing)
}

/// Token usage + turn count + duration for one run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RunMetrics {
    pub usage: UsageSummary,
    /// Number of LLM turns (counted from `Usage` events).
    pub turns: u64,
    /// Wall-clock duration from the transcript's `RunComplete`, if present.
    pub duration_ms: Option<u64>,
}

/// Full per-run metrics for a run in the store: [`run_usage`]'s tokens and
/// turns; the duration is the run record's wall clock once it has finished,
/// else the longest transcript `RunComplete`.
pub fn run_metrics(store: &RunStore, run_id: &str, pricing: &PricingConfig) -> RunMetrics {
    let (u, wall_clock) = UsageIndex::global().run_usage_and_wall_clock(store, run_id);
    RunMetrics {
        usage: summarize_run_usage(&u, pricing),
        turns: u.turns,
        duration_ms: wall_clock.or(u.duration_ms),
    }
}

/// Combine many summaries into one. Token fields add; `priced` ANDs across
/// inputs; `cost_usd` sums priced contributions (a `None` contributes 0 but
/// forces `priced = false` only if the input itself was unpriced). `runs` sums.
pub fn rollup(summaries: impl Iterator<Item = UsageSummary>) -> UsageSummary {
    let mut out = UsageSummary {
        priced: true,
        ..UsageSummary::default()
    };
    let mut any_cost = false;
    let mut cost_acc = 0.0_f64;
    for s in summaries {
        out.input_tokens += s.input_tokens;
        out.output_tokens += s.output_tokens;
        out.cached_tokens += s.cached_tokens;
        out.cache_write_tokens += s.cache_write_tokens;
        out.runs += s.runs;
        if let Some(c) = s.cost_usd {
            any_cost = true;
            cost_acc += c;
        }
        if !s.priced {
            out.priced = false;
        }
        out.partial |= s.partial;
        if out.pricing_error.is_none() {
            out.pricing_error = s.pricing_error;
        }
    }
    out.total_tokens = out.input_tokens + out.output_tokens;
    out.cost_usd = if any_cost { Some(cost_acc) } else { None };
    out
}

/// One per-turn point for the usage timeline. `turn` is a 1-based global index
/// across all contributing transcripts (in order); `label` is the grouping key
/// (step id for a run, run id for a session). `at`, `transcript` and
/// `transcript_turn` say when and where the call happened, so a client can map
/// a range of points onto transcripts, events, findings and messages.
///
/// The location fields default to absent on `Deserialize`, so a point from a
/// peer that predates them still parses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnPoint {
    pub turn: u64,
    pub label: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_cached: u64,
    #[serde(default)]
    pub tokens_cache_write: u64,
    /// When the call finished (the usage-ledger row's `at`). Absent for
    /// points read from a transcript with no ledger row (runs that predate
    /// the ledger): transcript `usage` events carry no time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<Utc>>,
    /// The transcript file this call is in: the ledger row's `transcript` as
    /// written, or — for a transcript folded without ledger rows — the path
    /// the run records for it (its step result's / unit checkpoint's
    /// `transcript_path`, a live event's path, a dispatched sub-run's file;
    /// for a session, the turn's `transcript_path`), never a coordinator
    /// mirror path it was resolved to. So it matches the `transcript_path`
    /// the CP serves on steps and units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    /// 1-based ordinal of this call among the transcript's non-compaction
    /// `usage` events — the N-th model call in that file, counting every such
    /// event in the file (ledger: among its `kind: turn` rows). Absent for a
    /// compaction call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_turn: Option<u64>,
}

/// A run id we are willing to join onto `<runs>/<id>/sub/` (no separators,
/// no `..`).
fn safe_run_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `own` labelled `run_id`, plus every transcript of `run_id`'s recursive
/// dispatch sub-run tree (`<runs>/<run_id>/sub/…`) that exists, labelled the
/// same. The one definition of "an agent run's transcripts" for the agent
/// runs list, session usage and the aggregates.
pub fn with_dispatch_children(
    run_store: &RunStore,
    run_id: &str,
    own: &Path,
) -> Vec<(String, PathBuf)> {
    let mut out = vec![(run_id.to_string(), own.to_path_buf())];
    if safe_run_id(run_id) {
        for kt in run_store.dispatched_transcripts([run_id]) {
            if kt.path.is_file() {
                out.push((run_id.to_string(), kt.path));
            }
        }
    }
    out
}
