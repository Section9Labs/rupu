//! Token-spend aggregation across one or more transcripts.
//!
//! Walks the JSONL event stream of each transcript, sums every
//! `Usage` event keyed by `(provider, model, agent)`, and returns a
//! flat list of rows. The CLI's `rupu usage` subcommand renders
//! these as a table.
//!
//! `Usage` events are emitted by the agent runtime once per turn.
//! The total run-level number reported in `RunComplete.total_tokens`
//! is intentionally NOT used here — it doesn't separate input from
//! output, and a multi-turn run's per-turn `Usage` sum is the
//! authoritative breakdown.

use crate::event::Event;
use crate::reader::JsonlReader;
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use std::path::Path;

/// Token counts of a set of calls: the long-context share of a
/// [`UsageRow`]. Same conventions as the row (`input` is the whole prompt,
/// `cached` / `cache_write` subsets of it, `cache_write_long` a subset of
/// `cache_write`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TierTokens {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub cache_write_long: u64,
}

impl TierTokens {
    pub fn add(&mut self, o: &TierTokens) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cached = self.cached.saturating_add(o.cached);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.cache_write_long = self.cache_write_long.saturating_add(o.cache_write_long);
    }
}

/// One billed call as a usage fold sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallUsage {
    pub tokens: TierTokens,
    /// The provider gave no cache-write count for the call.
    pub cache_write_unreported: bool,
    /// The model the provider served, when it differs from the requested one.
    pub served_model: Option<String>,
}

/// Where a model's long-context tier starts: `(provider, model)` → the
/// input-token boundary above which a call bills whole at the long tier, or
/// `None` when the model has none. Folds classify each call with it, so a
/// summed row can still be priced per tier. Production passes
/// `rupu_config::pricing::long_context_boundary` (built-in, so the result
/// is the same for every reader); [`no_long_context`] classifies nothing.
pub type LongContextBoundary<'a> = &'a dyn Fn(&str, &str) -> Option<u64>;

/// A [`LongContextBoundary`] under which no call is long — for callers that
/// only count tokens and never price them.
pub fn no_long_context(_provider: &str, _model: &str) -> Option<u64> {
    None
}

/// One row in an aggregated usage report. The `(provider, model,
/// agent)` triple is the natural primary key — the same agent run
/// against the same model twice rolls up into one row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageRow {
    pub provider: String,
    pub model: String,
    pub agent: String,
    /// Workflow name the run belongs to. Empty until a run-join populates it
    /// (see `rupu-cp`'s attribution join, tracked separately).
    pub workflow: String,
    /// Host the run executed on. Empty until a run-join populates it.
    pub host_id: String,
    /// Workspace/project the run belongs to. Empty until a run-join
    /// populates it.
    pub workspace_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Cache reads — a subset of `input_tokens`.
    pub cached_tokens: u64,
    /// Cache writes — a subset of `input_tokens`, like `cached_tokens`.
    pub cache_write_tokens: u64,
    /// The share of `cache_write_tokens` written at the provider's long
    /// cache lifetime (Anthropic 1 h, OpenAI 12 h).
    pub cache_write_long_tokens: u64,
    /// The tokens of the calls whose input was above
    /// `long_context_boundary` — a subset of the totals above, priced at
    /// the model's long-context tier. Kept per row so a sum of calls can
    /// still be priced per call's tier.
    pub long_context: TierTokens,
    /// The boundary the calls were classified with (built-in, see
    /// [`LongContextBoundary`]); `None` = none were classified long.
    pub long_context_boundary: Option<u64>,
    /// The largest single call's input folded into this row.
    pub max_call_input: u64,
    /// Calls whose provider did not report a cache-write count.
    pub cache_write_unreported_calls: u64,
    /// Models the provider reported serving when they differed from
    /// `model` (an alias), sorted and deduplicated. Pricing stays on `model`.
    pub served_models: Vec<String>,
    /// How many distinct transcripts contributed to this row.
    pub runs: u64,
}

impl UsageRow {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    /// Fold one call in (`runs` is the caller's business). `boundary` is
    /// the call's model's long-context boundary.
    pub fn add_call(&mut self, call: &CallUsage, boundary: Option<u64>) {
        let t = &call.tokens;
        self.input_tokens = self.input_tokens.saturating_add(t.input);
        self.output_tokens = self.output_tokens.saturating_add(t.output);
        self.cached_tokens = self.cached_tokens.saturating_add(t.cached);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(t.cache_write);
        self.cache_write_long_tokens = self
            .cache_write_long_tokens
            .saturating_add(t.cache_write_long);
        self.max_call_input = self.max_call_input.max(t.input);
        if call.cache_write_unreported {
            self.cache_write_unreported_calls += 1;
        }
        if let Some(b) = boundary {
            if self.long_context_boundary.is_none() {
                self.long_context_boundary = Some(b);
            }
            if t.input > b {
                self.long_context.add(t);
            }
        }
        if let Some(served) = &call.served_model {
            self.add_served_model(served);
        }
    }

    /// Fold another row of the same key in: sums, the larger max call, the
    /// union of served models. `runs` is added too.
    pub fn merge(&mut self, o: &UsageRow) {
        self.input_tokens = self.input_tokens.saturating_add(o.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(o.output_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(o.cached_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(o.cache_write_tokens);
        self.cache_write_long_tokens = self
            .cache_write_long_tokens
            .saturating_add(o.cache_write_long_tokens);
        self.long_context.add(&o.long_context);
        if self.long_context_boundary.is_none() {
            self.long_context_boundary = o.long_context_boundary;
        }
        self.max_call_input = self.max_call_input.max(o.max_call_input);
        self.cache_write_unreported_calls += o.cache_write_unreported_calls;
        for m in &o.served_models {
            self.add_served_model(m);
        }
        self.runs += o.runs;
    }

    fn add_served_model(&mut self, served: &str) {
        if served != self.model || self.model.is_empty() {
            if let Err(i) = self
                .served_models
                .binary_search_by(|m| m.as_str().cmp(served))
            {
                self.served_models.insert(i, served.to_string());
            }
        }
    }
}

/// Optional time-window filter for [`aggregate`]. `since` and
/// `until` compare against each run's `RunStart.started_at`. Either
/// bound may be `None`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TimeWindow {
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
}

impl TimeWindow {
    fn includes(&self, ts: DateTime<Utc>) -> bool {
        if let Some(s) = self.since {
            if ts < s {
                return false;
            }
        }
        if let Some(u) = self.until {
            if ts > u {
                return false;
            }
        }
        true
    }
}

/// Walk every transcript at `paths` and return the aggregated rows.
/// Unreadable / unparseable transcripts are skipped silently — same
/// policy as `rupu transcript list`.
///
/// Within each transcript:
/// - We need a `RunStart` to know `(provider, model, agent)` and
///   `started_at`. A transcript without `RunStart` is skipped.
/// - Every `Usage` event sums into the row keyed by that triple.
///   If a `Usage` event carries different `provider` / `model`
///   from the run-start values (e.g. mid-run model swap), the
///   event's own values win — so a model migration shows up
///   correctly in the breakdown.
/// - Each transcript bumps the `runs` counter on every row it
///   contributed to (typically 1).
///
/// Each call is classified against `boundary` as it is folded (see
/// [`UsageRow::long_context`]), so the rows can be priced per tier.
pub fn aggregate<P: AsRef<Path>>(
    paths: &[P],
    window: TimeWindow,
    boundary: LongContextBoundary<'_>,
) -> Vec<UsageRow> {
    let mut by_key: BTreeMap<(String, String, String), UsageRow> = BTreeMap::new();
    for path in paths {
        let Some(rows) = aggregate_one(path.as_ref(), window, boundary) else {
            continue;
        };
        for (key, row) in rows {
            let entry = by_key.entry(key.clone()).or_insert_with(|| UsageRow {
                provider: key.0,
                model: key.1,
                agent: key.2,
                ..UsageRow::default()
            });
            entry.merge(&row);
        }
    }
    let mut out: Vec<UsageRow> = by_key.into_values().collect();
    // Highest spend first; tiebreak by provider/model/agent for
    // deterministic ordering.
    out.sort_by(|a, b| {
        b.total_tokens().cmp(&a.total_tokens()).then_with(|| {
            (a.provider.as_str(), a.model.as_str(), a.agent.as_str()).cmp(&(
                b.provider.as_str(),
                b.model.as_str(),
                b.agent.as_str(),
            ))
        })
    });
    out
}

/// A transcript `Usage` event as `(provider, model, call)`; `None` for any
/// other event.
pub fn call_usage(ev: Event) -> Option<(String, String, CallUsage)> {
    match ev {
        Event::Usage {
            provider,
            model,
            served_model,
            input_tokens,
            output_tokens,
            cached_tokens,
            cache_write_tokens,
            cache_write_long_tokens,
            cache_write_unreported,
            ..
        } => Some((
            provider,
            model,
            CallUsage {
                tokens: TierTokens {
                    input: u64::from(input_tokens),
                    output: u64::from(output_tokens),
                    cached: u64::from(cached_tokens),
                    cache_write: u64::from(cache_write_tokens),
                    cache_write_long: u64::from(cache_write_long_tokens),
                },
                cache_write_unreported,
                served_model,
            },
        )),
        _ => None,
    }
}

/// Aggregate a single transcript. Returns `None` if the file is
/// missing a `RunStart` or falls outside the time window. Returns
/// `Some(empty)` if the run had no `Usage` events but did start —
/// callers can ignore empty rows.
fn aggregate_one(
    path: &Path,
    window: TimeWindow,
    boundary: LongContextBoundary<'_>,
) -> Option<BTreeMap<(String, String, String), UsageRow>> {
    let iter = JsonlReader::iter(path).ok()?;
    let mut start_provider: Option<String> = None;
    let mut start_model: Option<String> = None;
    let mut start_agent: Option<String> = None;
    let mut started_at: Option<DateTime<Utc>> = None;
    let mut by_key: BTreeMap<(String, String, String), UsageRow> = BTreeMap::new();

    for ev in iter {
        match ev {
            Ok(Event::RunStart {
                provider,
                model,
                agent,
                started_at: ts,
                ..
            }) => {
                start_provider = Some(provider);
                start_model = Some(model);
                start_agent = Some(agent);
                started_at = Some(ts);
            }
            Ok(ev @ Event::Usage { .. }) => {
                // Anchor on the run-start agent, but let the Usage
                // event override provider/model when they differ
                // (mid-run swap).
                let agent = match &start_agent {
                    Some(a) => a.clone(),
                    None => continue, // no run-start yet; skip the orphan
                };
                let Some((provider, model, call)) = call_usage(ev) else {
                    continue;
                };
                let b = boundary(&provider, &model);
                let row = by_key.entry((provider, model.clone(), agent)).or_default();
                row.model = model;
                row.add_call(&call, b);
            }
            // Ignore everything else — including parse errors that
            // bubble up from truncated lines.
            _ => {}
        }
    }

    let started_at = started_at?;
    if !window.includes(started_at) {
        return None;
    }
    let provider = start_provider?;
    let model = start_model?;
    let agent = start_agent?;

    // If the run produced no Usage events, still emit one zero-token
    // row keyed by (provider, model, agent) so the run is visible in
    // the output. Bumps `runs` so call counts stay accurate.
    if by_key.is_empty() {
        by_key.insert(
            (provider, model, agent),
            UsageRow {
                runs: 1,
                ..UsageRow::default()
            },
        );
        return Some(by_key);
    }

    // Backfill the (provider, model, agent) on every row + count this
    // transcript as 1 run for each row it contributed to.
    let mut filled: BTreeMap<(String, String, String), UsageRow> = BTreeMap::new();
    for ((p, m, a), mut r) in by_key {
        r.provider = p.clone();
        r.model = m.clone();
        r.agent = a.clone();
        // The served models were folded before `model` was set on the row;
        // drop one that equals the requested model.
        r.served_models.retain(|s| *s != m);
        r.runs = 1;
        filled.insert((p, m, a), r);
    }
    // Discard the borrow checker's warning about unused start_*
    // when we reach here; they were only used to anchor the
    // agent and ts above.
    let _ = (provider, model, agent, started_at);
    Some(filled)
}

#[allow(unused_imports)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, RunMode, RunStatus};
    use crate::writer::JsonlWriter;
    use chrono::Utc;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn write_transcript(dir: &Path, name: &str, events: &[Event]) -> PathBuf {
        let path = dir.join(name);
        let mut w = JsonlWriter::create(&path).unwrap();
        for ev in events {
            w.write(ev).unwrap();
        }
        path
    }

    fn run_start(agent: &str, provider: &str, model: &str) -> Event {
        Event::RunStart {
            run_id: format!("run_{agent}"),
            workspace_id: "ws".into(),
            agent: agent.into(),
            provider: provider.into(),
            model: model.into(),
            started_at: Utc::now(),
            mode: RunMode::Bypass,
            schema: None,
            system_prompt: None,
            codename: None,
            customer: None,
            launch_skills: Vec::new(),
            launch_preload_skills: Vec::new(),
            launch_args: Vec::new(),
        }
    }

    fn usage(provider: &str, model: &str, input: u32, output: u32) -> Event {
        Event::Usage {
            provider: provider.into(),
            model: model.into(),
            served_model: None,
            input_tokens: input,
            output_tokens: output,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: None,
        }
    }

    fn run_complete() -> Event {
        Event::RunComplete {
            run_id: "run".into(),
            status: RunStatus::Ok,
            total_tokens: 0,
            duration_ms: 100,
            error: None,
            outcome: None,
        }
    }

    #[test]
    fn empty_input_yields_no_rows() {
        let rows = aggregate::<PathBuf>(&[], TimeWindow::default(), &no_long_context);
        assert!(rows.is_empty());
    }

    #[test]
    fn single_run_with_two_usage_events_sums() {
        let tmp = TempDir::new().unwrap();
        let p = write_transcript(
            tmp.path(),
            "a.jsonl",
            &[
                run_start("reviewer", "anthropic", "claude-sonnet-4-6"),
                usage("anthropic", "claude-sonnet-4-6", 100, 50),
                usage("anthropic", "claude-sonnet-4-6", 200, 75),
                run_complete(),
            ],
        );
        let rows = aggregate(&[p], TimeWindow::default(), &no_long_context);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider, "anthropic");
        assert_eq!(rows[0].model, "claude-sonnet-4-6");
        assert_eq!(rows[0].agent, "reviewer");
        assert_eq!(rows[0].input_tokens, 300);
        assert_eq!(rows[0].output_tokens, 125);
        assert_eq!(rows[0].runs, 1);
    }

    #[test]
    fn rolls_up_across_transcripts_keyed_by_provider_model_agent() {
        let tmp = TempDir::new().unwrap();
        let a = write_transcript(
            tmp.path(),
            "a.jsonl",
            &[
                run_start("reviewer", "anthropic", "claude-sonnet-4-6"),
                usage("anthropic", "claude-sonnet-4-6", 100, 50),
            ],
        );
        let b = write_transcript(
            tmp.path(),
            "b.jsonl",
            &[
                run_start("reviewer", "anthropic", "claude-sonnet-4-6"),
                usage("anthropic", "claude-sonnet-4-6", 50, 25),
            ],
        );
        let c = write_transcript(
            tmp.path(),
            "c.jsonl",
            &[
                run_start("fixer", "anthropic", "claude-sonnet-4-6"),
                usage("anthropic", "claude-sonnet-4-6", 10, 5),
            ],
        );
        let rows = aggregate(&[a, b, c], TimeWindow::default(), &no_long_context);
        assert_eq!(rows.len(), 2, "two unique (provider,model,agent) triples");
        // Sorted by total_tokens desc — reviewer row first.
        assert_eq!(rows[0].agent, "reviewer");
        assert_eq!(rows[0].input_tokens, 150);
        assert_eq!(rows[0].output_tokens, 75);
        assert_eq!(rows[0].runs, 2);
        assert_eq!(rows[1].agent, "fixer");
        assert_eq!(rows[1].runs, 1);
    }

    #[test]
    fn distinct_requested_models_do_not_collapse_under_shared_served_model() {
        // Regression: Anthropic's API echoes ONE served id
        // (`claude-mythos-preview`) for every Claude request. Usage
        // must be attributed to the *requested* model so two distinct
        // requested models stay two rows instead of collapsing to one.
        let tmp = TempDir::new().unwrap();
        let opus = Event::Usage {
            provider: "anthropic".into(),
            model: "claude-opus-4-8".into(),
            served_model: Some("claude-mythos-preview".into()),
            input_tokens: 100,
            output_tokens: 50,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: None,
        };
        let sonnet = Event::Usage {
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            served_model: Some("claude-mythos-preview".into()),
            input_tokens: 30,
            output_tokens: 10,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: None,
        };
        let p = write_transcript(
            tmp.path(),
            "multi.jsonl",
            &[
                run_start("reviewer", "anthropic", "claude-opus-4-8"),
                opus,
                sonnet,
                run_complete(),
            ],
        );
        let rows = aggregate(&[p], TimeWindow::default(), &no_long_context);
        assert_eq!(
            rows.len(),
            2,
            "two distinct requested models must not collapse under the shared served id"
        );
        let opus_row = rows
            .iter()
            .find(|r| r.model == "claude-opus-4-8")
            .expect("opus row keyed by requested model");
        assert_eq!(opus_row.input_tokens, 100);
        assert_eq!(opus_row.output_tokens, 50);
        let sonnet_row = rows
            .iter()
            .find(|r| r.model == "claude-sonnet-4-6")
            .expect("sonnet row keyed by requested model");
        assert_eq!(sonnet_row.input_tokens, 30);
        assert_eq!(sonnet_row.output_tokens, 10);
    }

    #[test]
    fn cache_write_tokens_sum_within_and_across_transcripts() {
        let tmp = TempDir::new().unwrap();
        let with_write = |input: u32, write: u32| Event::Usage {
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            served_model: None,
            input_tokens: input,
            output_tokens: 1,
            cached_tokens: 0,
            cache_write_tokens: write,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            purpose: None,
        };
        let a = write_transcript(
            tmp.path(),
            "a.jsonl",
            &[
                run_start("reviewer", "anthropic", "claude-sonnet-4-6"),
                with_write(100, 30),
                with_write(100, 5),
            ],
        );
        let b = write_transcript(
            tmp.path(),
            "b.jsonl",
            &[
                run_start("reviewer", "anthropic", "claude-sonnet-4-6"),
                with_write(50, 7),
            ],
        );
        let rows = aggregate(&[a, b], TimeWindow::default(), &no_long_context);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cache_write_tokens, 42);
        assert_eq!(rows[0].input_tokens, 250);
    }

    #[test]
    fn time_window_filters_by_started_at() {
        let tmp = TempDir::new().unwrap();
        let now = Utc::now();
        let mut early = run_start("a", "anthropic", "m");
        if let Event::RunStart {
            ref mut started_at, ..
        } = early
        {
            *started_at = now - chrono::Duration::days(7);
        }
        let mut late = run_start("a", "anthropic", "m");
        if let Event::RunStart {
            ref mut started_at, ..
        } = late
        {
            *started_at = now;
        }
        let early_p = write_transcript(
            tmp.path(),
            "early.jsonl",
            &[early, usage("anthropic", "m", 1, 1)],
        );
        let late_p = write_transcript(
            tmp.path(),
            "late.jsonl",
            &[late, usage("anthropic", "m", 1, 1)],
        );

        let window = TimeWindow {
            since: Some(now - chrono::Duration::days(1)),
            until: None,
        };
        let rows = aggregate(&[early_p, late_p], window, &no_long_context);
        assert_eq!(rows.len(), 1, "only the recent run is included");
        assert_eq!(rows[0].input_tokens, 1);
        assert_eq!(rows[0].runs, 1);
    }

    #[test]
    fn run_with_no_usage_events_still_counts_as_one_run() {
        let tmp = TempDir::new().unwrap();
        let p = write_transcript(
            tmp.path(),
            "no-usage.jsonl",
            &[
                run_start("a", "anthropic", "m"),
                // No Usage events between start and complete.
                run_complete(),
            ],
        );
        let rows = aggregate(&[p], TimeWindow::default(), &no_long_context);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].runs, 1);
        assert_eq!(rows[0].input_tokens, 0);
        assert_eq!(rows[0].output_tokens, 0);
    }

    #[test]
    fn missing_run_start_skips_the_transcript() {
        let tmp = TempDir::new().unwrap();
        let p = write_transcript(
            tmp.path(),
            "broken.jsonl",
            &[
                // No RunStart — only Usage. This should be skipped
                // silently rather than counted under empty
                // (provider,model,agent).
                usage("anthropic", "m", 100, 100),
            ],
        );
        let rows = aggregate(&[p], TimeWindow::default(), &no_long_context);
        assert!(rows.is_empty());
    }

    #[test]
    fn calls_past_the_boundary_are_kept_as_the_rows_long_share() {
        let tmp = TempDir::new().unwrap();
        let p = write_transcript(
            tmp.path(),
            "t.jsonl",
            &[
                run_start("a", "openai-codex", "gpt-6-astra"),
                usage("openai-codex", "gpt-6-astra", 300_000, 3_500),
                usage("openai-codex", "gpt-6-astra", 100_000, 3_500),
                run_complete(),
            ],
        );
        let boundary = |_: &str, m: &str| (m == "gpt-6-astra").then_some(272_000);
        let rows = aggregate(&[&p], TimeWindow::default(), &boundary);
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.input_tokens, 400_000);
        assert_eq!(r.long_context.input, 300_000);
        assert_eq!(r.long_context.output, 3_500);
        assert_eq!(r.long_context_boundary, Some(272_000));
        assert_eq!(r.max_call_input, 300_000);
        // No classifier: nothing is long.
        let flat = aggregate(&[&p], TimeWindow::default(), &no_long_context);
        assert_eq!(flat[0].long_context, TierTokens::default());
        assert_eq!(flat[0].long_context_boundary, None);
    }

    #[test]
    fn served_models_and_unreported_writes_are_kept_on_the_row() {
        let tmp = TempDir::new().unwrap();
        let served = |s: Option<&str>, unreported: bool| Event::Usage {
            provider: "openai-codex".into(),
            model: "gpt-daybreak-blue-latest".into(),
            served_model: s.map(str::to_string),
            input_tokens: 10,
            output_tokens: 1,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cache_write_long_tokens: 0,
            cache_write_unreported: unreported,
            purpose: None,
        };
        let p = write_transcript(
            tmp.path(),
            "t.jsonl",
            &[
                run_start("a", "openai-codex", "gpt-daybreak-blue-latest"),
                served(Some("gpt-5.6-sol"), true),
                served(Some("gpt-5.6-sol"), false),
                served(None, false),
                run_complete(),
            ],
        );
        let rows = aggregate(&[&p], TimeWindow::default(), &no_long_context);
        assert_eq!(rows[0].model, "gpt-daybreak-blue-latest");
        assert_eq!(rows[0].served_models, vec!["gpt-5.6-sol".to_string()]);
        assert_eq!(rows[0].cache_write_unreported_calls, 1);
    }
}
