//! The token fold: sums usage ledgers (`usage.jsonl`) into per-model and
//! grand totals, and
//! [`LedgerUsageSource`], the budget enforcer's [`UsageSource`] built on it
//! (`budget.tokens` from the folded tokens, `budget.usd` from those tokens
//! priced through the layered `[pricing]` config).
//!
//! Each line is a [`rupu_orchestrator::usage_ledger::LedgerRow`]. The fold is
//! tolerant the way the ledger's other readers are: a missing file contributes
//! nothing, and a blank, non-JSON, non-UTF-8 or partially written line is
//! skipped rather than failing the fold (a ledger is appended to by live
//! processes, so the tail line can be mid-write). Rows are de-duplicated by
//! `LedgerRow.id` across ALL the files read, so a line seen twice (a re-read, a
//! mirror replay, one row present in two ledgers) counts once.
//!
//! An agentiflow's spend is its own ledger (`<run dir>/usage.jsonl`): the
//! lead writes it, an in-process sub-agent is charged to it, and a unit
//! process (launched with `--usage-root`) and its own children copy each call
//! there as a [`LedgerRow::rollup`] row besides their own ledger (W7, L5).
//! Rollup rows count here; the CP's reports skip them.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rupu_config::pricing::lookup;
use rupu_config::PricingConfig;
use rupu_orchestrator::usage_ledger::LedgerRow;

use crate::budget::UsageSource;

/// A token count, in the ledger's own terms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tokens {
    /// Input tokens, INCLUDING the cache reads and cache writes below.
    pub input: u64,
    /// Output tokens (already inclusive of any reasoning tokens the provider
    /// bills as output).
    pub output: u64,
    /// Cache reads: a subset of `input`.
    pub cached: u64,
    /// Cache writes: a subset of `input`.
    pub cache_write: u64,
}

impl Tokens {
    /// The tokens a `budget.tokens` cap counts: input plus output. `cached` and
    /// `cache_write` are subsets of `input`, so adding them would double count.
    pub fn billable(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    /// Add `other` into `self`, saturating rather than overflowing.
    pub fn add(&mut self, other: &Tokens) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cached = self.cached.saturating_add(other.cached);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }
}

impl std::ops::AddAssign<&Tokens> for Tokens {
    fn add_assign(&mut self, other: &Tokens) {
        self.add(other);
    }
}

/// The folded usage of a set of ledgers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenTotals {
    /// Tokens per `(provider, model)`.
    pub by_model: BTreeMap<(String, String), Tokens>,
    /// The sum over every model.
    pub total: Tokens,
    /// The same calls per `(provider, model)` as fold rows, each call
    /// classified by its model's built-in long-context boundary and, by its
    /// row's `at`, into its built-in price period as it is recorded — what
    /// [`price_totals`] prices, so a call past the boundary bills at its
    /// long tier, and a call at the price of its date, even after it is
    /// summed.
    pub rows: BTreeMap<(String, String), rupu_transcript::UsageRow>,
}

impl TokenTotals {
    fn record(&mut self, row: &LedgerRow) {
        let t = Tokens {
            input: row.input_tokens,
            output: row.output_tokens,
            cached: row.cached_tokens,
            cache_write: row.cache_write_tokens,
        };
        let key = (row.provider.clone(), row.model.clone());
        self.by_model.entry(key.clone()).or_default().add(&t);
        self.total.add(&t);
        let boundary = rupu_config::pricing::long_context_boundary(&row.provider, &row.model);
        let on = row.at.date_naive();
        let period = rupu_config::pricing::price_period(&row.provider, &row.model, on);
        self.rows
            .entry(key)
            .or_insert_with(|| rupu_transcript::UsageRow {
                provider: row.provider.clone(),
                model: row.model.clone(),
                ..Default::default()
            })
            .add_call(
                &rupu_transcript::CallUsage {
                    tokens: rupu_transcript::TierTokens {
                        input: row.input_tokens,
                        output: row.output_tokens,
                        cached: row.cached_tokens,
                        cache_write: row.cache_write_tokens,
                        cache_write_long: row.cache_write_long_tokens,
                    },
                    cache_write_unreported: row.cache_write_unreported,
                    served_model: row.served_model.clone(),
                },
                boundary,
                period,
            );
    }
}

/// Fold every `usage.jsonl` in `usage_jsonl_paths` into [`TokenTotals`].
///
/// Rows are de-duplicated by `LedgerRow.id` across all the files. A path that
/// does not exist (a unit that never called a model) or cannot be read
/// contributes nothing, and an unparseable line is skipped. See the module docs
/// for the `dispatch_agent` undercount.
pub fn fold_tokens(usage_jsonl_paths: &[PathBuf]) -> TokenTotals {
    let mut totals = TokenTotals::default();
    let mut seen: HashSet<String> = HashSet::new();
    for path in usage_jsonl_paths {
        fold_file(path, &mut seen, &mut totals);
    }
    totals
}

fn fold_file(path: &Path, seen: &mut HashSet<String>, totals: &mut TokenTotals) {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), error = %e, "usage fold: cannot open ledger");
            }
            return;
        }
    };
    // Split on raw bytes so one non-UTF-8 line cannot fail the whole file.
    for line in std::io::BufReader::new(file).split(b'\n') {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "usage fold: read failed");
                return;
            }
        };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<LedgerRow>(&line) else {
            continue; // garbled, foreign or half-written line
        };
        if seen.insert(row.id.clone()) {
            totals.record(&row);
        }
    }
}

/// A `(provider, model)` bucket that spent billable tokens but has no price,
/// so its spend is counted as `$0` against a `budget.usd` cap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpricedModel {
    pub provider: String,
    pub model: String,
    /// Billable (input + output) tokens this bucket spent, uncounted by usd.
    pub tokens: u64,
}

/// A priced read of folded usage: the USD cost of the buckets that have a
/// price, the billable token total, and every bucket that carried billable
/// tokens with no price. A non-empty `unpriced` means a `budget.usd` cap
/// cannot bound that spend (it reads as `$0`), which the operator-facing
/// surfaces surface as a loud "not enforced" signal rather than a silent zero.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PricedSpend {
    pub usd: f64,
    pub tokens: u64,
    /// `(provider, model)` buckets with billable tokens and no price, in
    /// sorted (`BTreeMap`) order so the report is deterministic.
    pub unpriced: Vec<UnpricedModel>,
}

/// Fold `paths` (deduped by row id, tolerant of unreadable or half-written
/// lines) and price the result through `pricing`.
///
/// This is the one place that turns folded tokens into USD and names the
/// unpriced models, shared by the budget meter ([`LedgerUsageSource`]) and the
/// `rupu agentiflow status` report so the two can never disagree about what a
/// model costs or whether it is priced at all.
pub fn price_ledgers(paths: &[PathBuf], pricing: &PricingConfig) -> PricedSpend {
    price_totals(&fold_tokens(paths), pricing)
}

/// Price already-folded totals. See [`price_ledgers`].
pub(crate) fn price_totals(totals: &TokenTotals, pricing: &PricingConfig) -> PricedSpend {
    let mut out = PricedSpend {
        tokens: totals.total.billable(),
        ..PricedSpend::default()
    };
    for ((provider, model), t) in &totals.by_model {
        let row = totals.rows.get(&(provider.clone(), model.clone()));
        match row.and_then(|r| rupu_orchestrator::usage_summary::price_row(pricing, r)) {
            Some(c) => out.usd += c.usd,
            None if t.billable() > 0 => out.unpriced.push(UnpricedModel {
                provider: provider.clone(),
                model: model.clone(),
                tokens: t.billable(),
            }),
            None => {}
        }
    }
    out
}

/// Whether `provider` / `model` has a USD price under `pricing` (a user
/// `[pricing.<provider>."<model>"]` entry or the built-in table). Asked as
/// of today; a model the built-in table prices has a price at every date.
///
/// This is the launch-time gate on `budget.usd`: a cap on spend that cannot be
/// priced would read `$0` forever, so it must not be treated as enforced. The
/// per-agent `[pricing.agents.*]` fallback is NOT consulted (here or in the
/// meter): the fold is keyed by `(provider, model)`, not by agent, so pricing
/// a private endpoint means a `[pricing.<provider>."<model>"]` entry.
pub(crate) fn usd_is_priceable(pricing: &PricingConfig, provider: &str, model: &str) -> bool {
    lookup(pricing, provider, model, "").is_some()
}

/// The ledger-backed [`UsageSource`] for a running agentiflow: what its lead
/// and every child it launched have spent, read from the flow's
/// `usage.jsonl` on every query (the lead's own rows, and each child's,
/// charged there through its root ledger).
///
/// Tokens are [`Tokens::billable`] (input + output; cache reads and writes are
/// subsets of input). USD prices each `(provider, model)` bucket's input /
/// output / cache counts with [`rupu_config::pricing::ModelPricing::cost_usd`];
/// a model with no price contributes `$0` (and is logged once, since its spend
/// is then invisible to a `budget.usd` cap).
///
/// The envelope queries each dimension once per round, and each query re-folds
/// the ledger (it is small and rounds are minutes apart); there is no cache to
/// go stale against a unit still writing.
pub struct LedgerUsageSource {
    ledger: PathBuf,
    pricing: PricingConfig,
    /// `(provider, model)` pairs already warned about as unpriced.
    warned_unpriced: Mutex<BTreeSet<(String, String)>>,
}

impl LedgerUsageSource {
    pub fn new(ledger: PathBuf, pricing: PricingConfig) -> Self {
        Self {
            ledger,
            pricing,
            warned_unpriced: Mutex::new(BTreeSet::new()),
        }
    }

    /// Fold the flow's ledger once. Both budget dimensions are derived from
    /// one of these.
    pub fn fold_all(&self) -> TokenTotals {
        fold_tokens(std::slice::from_ref(&self.ledger))
    }

    /// The USD cost of `totals`: each `(provider, model)` bucket priced on its
    /// own, summed; an unpriced bucket adds `0`.
    fn price(&self, totals: &TokenTotals) -> f64 {
        let priced = price_totals(totals, &self.pricing);
        for m in &priced.unpriced {
            self.warn_unpriced_once(&m.provider, &m.model);
        }
        priced.usd
    }

    fn warn_unpriced_once(&self, provider: &str, model: &str) {
        let first = self
            .warned_unpriced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((provider.to_string(), model.to_string()));
        if first {
            tracing::warn!(
                provider,
                model,
                "no price for this model: its spend is counted as $0 against budget.usd \
                 (budget.tokens still counts it); add a [pricing.<provider>.\"<model>\"] entry"
            );
        }
    }
}

impl UsageSource for LedgerUsageSource {
    fn spent_usd(&self) -> f64 {
        self.price(&self.fold_all())
    }

    fn spent_tokens(&self) -> u64 {
        self.fold_all().total.billable()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rupu_orchestrator::usage_ledger::{LedgerKind, LEDGER_VERSION};
    use std::io::Write as _;

    #[allow(clippy::too_many_arguments)]
    fn row(
        id: &str,
        provider: &str,
        model: &str,
        input: u64,
        output: u64,
        cached: u64,
        cache_write: u64,
    ) -> LedgerRow {
        LedgerRow {
            v: LEDGER_VERSION,
            id: id.into(),
            at: Utc::now(),
            kind: LedgerKind::Turn,
            step_id: None,
            unit_index: None,
            unit_key: None,
            agent_run_id: "ar_1".into(),
            parent_agent_run_id: None,
            transcript: PathBuf::from("/t/x.jsonl"),
            agent: "recon".into(),
            provider: provider.into(),
            model: model.into(),
            input_tokens: input,
            output_tokens: output,
            cached_tokens: cached,
            cache_write_tokens: cache_write,
            cache_write_long_tokens: 0,
            cache_write_unreported: false,
            served_model: None,
            rollup: false,
        }
    }

    fn line(r: &LedgerRow) -> Vec<u8> {
        let mut v = serde_json::to_vec(r).unwrap();
        v.push(b'\n');
        v
    }

    fn write_ledger(path: &Path, rows: &[LedgerRow]) {
        let mut bytes = Vec::new();
        for r in rows {
            bytes.extend(line(r));
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn key(provider: &str, model: &str) -> (String, String) {
        (provider.to_string(), model.to_string())
    }

    #[test]
    fn a_budget_prices_each_call_at_its_own_long_context_tier() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        write_ledger(
            &path,
            &[
                row("a", "openai-codex", "gpt-6-astra", 300_000, 3_500, 0, 0),
                row("b", "openai-codex", "gpt-6-astra", 100_000, 3_500, 0, 0),
            ],
        );
        let pricing = PricingConfig::default();
        let price = lookup(&pricing, "openai-codex", "gpt-6-astra", "").unwrap();
        let call = |input, output| rupu_config::CallTokens {
            input,
            output,
            ..Default::default()
        };
        let want = price.cost_usd_call(&call(300_000, 3_500)).usd
            + price.cost_usd_call(&call(100_000, 3_500)).usd;
        let spend = price_ledgers(&[path], &pricing);
        assert!((spend.usd - want).abs() < 1e-9, "{} vs {want}", spend.usd);
        assert_eq!(spend.tokens, 407_000);
    }

    #[test]
    fn a_budget_prices_each_call_at_the_price_of_its_date() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        let dated = |id: &str, at: &str| LedgerRow {
            at: at.parse().unwrap(),
            ..row(id, "gemini", "gemini-2.5-pro", 1_000_000, 0, 0, 0)
        };
        write_ledger(
            &path,
            &[
                dated("a", "2026-11-30T12:00:00Z"),
                dated("b", "2026-12-01T12:00:00Z"),
                dated("c", "2027-01-01T12:00:00Z"),
            ],
        );
        // 1M input each at 1.25, then 0.75 (3.8 Flash's intro rate), then 1.50.
        let spend = price_ledgers(&[path], &PricingConfig::default());
        assert!((spend.usd - 3.5).abs() < 1e-9, "{}", spend.usd);
    }

    #[test]
    fn folds_lead_and_unit_ledgers_per_model_and_in_total() {
        let dir = tempfile::tempdir().unwrap();
        let lead = dir.path().join("lead-usage.jsonl");
        let unit = dir.path().join("unit-usage.jsonl");
        write_ledger(
            &lead,
            &[
                row("01A", "anthropic", "opus", 1000, 100, 400, 50),
                row("01B", "anthropic", "opus", 2000, 200, 0, 0),
            ],
        );
        write_ledger(
            &unit,
            &[
                row("01C", "anthropic", "opus", 500, 50, 10, 5),
                row("01D", "openai", "gpt-x", 300, 30, 0, 0),
            ],
        );

        let got = fold_tokens(&[lead, unit]);

        assert_eq!(
            got.by_model[&key("anthropic", "opus")],
            Tokens {
                input: 3500,
                output: 350,
                cached: 410,
                cache_write: 55,
            }
        );
        assert_eq!(
            got.by_model[&key("openai", "gpt-x")],
            Tokens {
                input: 300,
                output: 30,
                cached: 0,
                cache_write: 0,
            }
        );
        assert_eq!(got.by_model.len(), 2);
        assert_eq!(
            got.total,
            Tokens {
                input: 3800,
                output: 380,
                cached: 410,
                cache_write: 55,
            }
        );
        // Cache tokens are subsets of input: billable is input + output only.
        assert_eq!(got.total.billable(), 3800 + 380);
    }

    #[test]
    fn a_duplicated_row_id_counts_once_across_and_within_files() {
        let dir = tempfile::tempdir().unwrap();
        let lead = dir.path().join("lead.jsonl");
        let unit = dir.path().join("unit.jsonl");
        let dup = row("01DUP", "anthropic", "opus", 700, 70, 0, 0);
        // Twice in the lead's file, and once more in the unit's.
        write_ledger(
            &lead,
            &[
                dup.clone(),
                row("01A", "anthropic", "opus", 100, 10, 0, 0),
                dup.clone(),
            ],
        );
        write_ledger(
            &unit,
            &[dup, row("01B", "anthropic", "opus", 200, 20, 0, 0)],
        );

        let got = fold_tokens(&[lead.clone(), unit.clone()]);
        assert_eq!(got.total.input, 700 + 100 + 200);
        assert_eq!(got.total.output, 70 + 10 + 20);
        assert_eq!(
            got.by_model[&key("anthropic", "opus")],
            got.total,
            "one model: its tokens are the total"
        );

        // Re-reading the same files (a re-listed path) changes nothing.
        let again = fold_tokens(&[lead.clone(), unit, lead]);
        assert_eq!(again, got);
    }

    #[test]
    fn a_missing_path_contributes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("usage.jsonl");
        write_ledger(&real, &[row("01A", "anthropic", "opus", 10, 5, 0, 0)]);
        let missing = dir.path().join("runs").join("run_gone").join("usage.jsonl");

        let got = fold_tokens(&[missing.clone(), real, missing.clone()]);
        assert_eq!(got.total.billable(), 15);

        assert_eq!(fold_tokens(&[missing]), TokenTotals::default());
        assert_eq!(fold_tokens(&[]), TokenTotals::default());
    }

    #[test]
    fn junk_blank_and_non_utf8_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(&line(&row("01A", "anthropic", "opus", 100, 10, 0, 0)))
            .unwrap();
        f.write_all(b"not json at all\n").unwrap();
        f.write_all(b"\n   \n").unwrap();
        f.write_all(b"{\"v\":1,\"id\":\"01X\"}\n").unwrap(); // JSON, but not a row
        f.write_all(&[0xff, 0xfe, 0xfd, b'\n']).unwrap(); // not UTF-8
        f.write_all(&line(&row("01B", "anthropic", "opus", 200, 20, 0, 0)))
            .unwrap();
        // A half-written tail line (no newline) from a live writer.
        let mut tail = serde_json::to_vec(&row("01C", "anthropic", "opus", 999, 99, 0, 0)).unwrap();
        tail.truncate(tail.len() / 2);
        f.write_all(&tail).unwrap();
        drop(f);

        let got = fold_tokens(&[path]);
        assert_eq!(got.total.input, 300);
        assert_eq!(got.total.output, 30);
    }

    #[test]
    fn a_row_without_cache_write_tokens_reads_as_zero() {
        // Ledgers written before `cache_write_tokens` existed still fold.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.jsonl");
        let mut v = serde_json::to_value(row("01A", "anthropic", "opus", 40, 4, 8, 0)).unwrap();
        v.as_object_mut().unwrap().remove("cache_write_tokens");
        v.as_object_mut().unwrap().remove("cached_tokens");
        std::fs::write(&path, format!("{v}\n")).unwrap();

        let got = fold_tokens(&[path]);
        assert_eq!(
            got.total,
            Tokens {
                input: 40,
                output: 4,
                cached: 0,
                cache_write: 0,
            }
        );
    }

    #[test]
    fn tokens_add_saturates() {
        let mut a = Tokens {
            input: u64::MAX,
            output: 1,
            cached: 0,
            cache_write: 0,
        };
        a += &Tokens {
            input: 5,
            output: 2,
            cached: 3,
            cache_write: 4,
        };
        assert_eq!(a.input, u64::MAX);
        assert_eq!(a.output, 3);
        assert_eq!(a.billable(), u64::MAX);
    }

    // ---- LedgerUsageSource ---------------------------------------------------

    use crate::budget::{Budget, BudgetEnforcer, BudgetStage};
    use rupu_config::ModelPricing;

    /// `[pricing.priced."m"]`: $2 / Mtok in, $10 / Mtok out, $0.5 / Mtok cache
    /// reads, $4 / Mtok cache writes.
    fn test_pricing() -> PricingConfig {
        let mut cfg = PricingConfig::default();
        cfg.models.entry("priced".into()).or_default().insert(
            "m".into(),
            ModelPricing {
                input_per_mtok: 2.0,
                output_per_mtok: 10.0,
                cached_input_per_mtok: Some(0.5),
                cache_write_per_mtok: Some(4.0),
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        cfg
    }

    struct Rig {
        _tmp: tempfile::TempDir,
        global: PathBuf,
        lead_usage: PathBuf,
    }

    impl Rig {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let global = tmp.path().join("global");
            let run_dir = tmp.path().join("af_run");
            std::fs::create_dir_all(&global).unwrap();
            std::fs::create_dir_all(&run_dir).unwrap();
            Rig {
                lead_usage: run_dir.join("usage.jsonl"),
                _tmp: tmp,
                global,
            }
        }

        fn source(&self, pricing: PricingConfig) -> LedgerUsageSource {
            LedgerUsageSource::new(self.lead_usage.clone(), pricing)
        }

        /// A unit's calls, copied to the flow's ledger as rollup rows the
        /// way a unit launched with `--usage-root` copies them.
        fn unit_with(&self, _participant: &str, rows: &[LedgerRow]) {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.lead_usage)
                .unwrap();
            for r in rows {
                let r = LedgerRow {
                    rollup: true,
                    ..r.clone()
                };
                f.write_all(&line(&r)).unwrap();
            }
        }
    }

    #[test]
    fn the_source_sums_the_leads_and_every_launched_units_billable_tokens() {
        let rig = Rig::new();
        write_ledger(
            &rig.lead_usage,
            &[row("01A", "priced", "m", 1000, 100, 400, 50)],
        );
        rig.unit_with("recon#1", &[row("01B", "priced", "m", 500, 50, 10, 0)]);
        rig.unit_with("recon#2", &[row("01C", "other", "x", 300, 30, 0, 0)]);
        // A run's own ledger outside the flow is not this flow's spend.
        let stray = rig.global.join("runs").join("run_stranger");
        std::fs::create_dir_all(&stray).unwrap();
        write_ledger(
            &stray.join("usage.jsonl"),
            &[row("01Z", "priced", "m", 9_000_000, 9_000_000, 0, 0)],
        );

        let src = rig.source(test_pricing());
        // input + output only: cached / cache_write are subsets of input.
        assert_eq!(src.spent_tokens(), (1000 + 100) + (500 + 50) + (300 + 30));
        assert_eq!(src.fold_all().total.billable(), src.spent_tokens());
    }

    #[test]
    fn the_source_prices_each_model_bucket_and_counts_unpriced_models_as_zero() {
        let rig = Rig::new();
        // Lead: 1M in (400k cache reads, 100k cache writes) + 200k out, priced.
        write_ledger(
            &rig.lead_usage,
            &[row(
                "01A", "priced", "m", 1_000_000, 200_000, 400_000, 100_000,
            )],
        );
        // A unit on the same model plus one on a model nothing prices.
        rig.unit_with("recon#1", &[row("01B", "priced", "m", 500_000, 0, 0, 0)]);
        rig.unit_with(
            "recon#2",
            &[row(
                "01C", "mystery", "no-price", 7_000_000, 7_000_000, 0, 0,
            )],
        );

        let src = rig.source(test_pricing());
        let price = test_pricing().models["priced"]["m"];
        let want =
            price.cost_usd(1_000_000, 200_000, 400_000, 100_000) + price.cost_usd(500_000, 0, 0, 0);
        assert!(want > 0.0);
        let got = src.spent_usd();
        assert!((got - want).abs() < 1e-9, "{got} vs {want}");
        // The unpriced model's tokens still count against budget.tokens.
        assert_eq!(
            src.spent_tokens(),
            1_000_000 + 200_000 + 500_000 + 14_000_000
        );
    }

    #[test]
    fn price_ledgers_names_every_unpriced_model_that_spent_billable_tokens() {
        let rig = Rig::new();
        // One priced bucket, and two unpriced ones (fake model ids no built-in
        // vendor price can match), plus a cache-only bucket (zero billable)
        // that must NOT be named.
        write_ledger(
            &rig.lead_usage,
            &[
                row("01A", "priced", "m", 1_000_000, 200_000, 0, 0),
                row("01B", "acme", "red-5", 3_000_000, 1_000_000, 0, 0),
                row("01C", "acme", "blue-9", 500_000, 0, 0, 0),
                row("01D", "ghost", "cache-only", 0, 0, 0, 7_000),
            ],
        );

        let got = price_ledgers(std::slice::from_ref(&rig.lead_usage), &test_pricing());

        let price = test_pricing().models["priced"]["m"];
        let want_usd = price.cost_usd(1_000_000, 200_000, 0, 0);
        assert!(
            (got.usd - want_usd).abs() < 1e-9,
            "{} vs {want_usd}",
            got.usd
        );
        assert_eq!(got.tokens, 1_200_000 + 4_000_000 + 500_000);
        // Deterministic (BTreeMap) order; the cache-only bucket is absent.
        assert_eq!(
            got.unpriced,
            vec![
                UnpricedModel {
                    provider: "acme".into(),
                    model: "blue-9".into(),
                    tokens: 500_000,
                },
                UnpricedModel {
                    provider: "acme".into(),
                    model: "red-5".into(),
                    tokens: 4_000_000,
                },
            ]
        );
    }

    #[test]
    fn price_ledgers_with_everything_priced_names_nothing() {
        let rig = Rig::new();
        write_ledger(
            &rig.lead_usage,
            &[row("01A", "priced", "m", 1000, 100, 0, 0)],
        );
        let got = price_ledgers(std::slice::from_ref(&rig.lead_usage), &test_pricing());
        assert!(got.usd > 0.0);
        assert!(got.unpriced.is_empty());
    }

    #[test]
    fn with_no_pricing_for_any_model_the_usd_spent_is_zero() {
        let rig = Rig::new();
        write_ledger(
            &rig.lead_usage,
            &[row(
                "01A", "mystery", "no-price", 1_000_000, 1_000_000, 0, 0,
            )],
        );
        let src = rig.source(PricingConfig::default());
        assert_eq!(src.spent_usd(), 0.0);
        assert_eq!(src.spent_tokens(), 2_000_000);
    }

    #[test]
    fn a_source_with_no_ledgers_yet_reports_nothing_spent() {
        let rig = Rig::new();
        let src = rig.source(test_pricing());
        assert_eq!(src.spent_tokens(), 0);
        assert_eq!(src.spent_usd(), 0.0);
    }

    #[test]
    fn the_source_re_reads_the_ledgers_on_every_query() {
        let rig = Rig::new();
        let src = rig.source(test_pricing());
        assert_eq!(src.spent_tokens(), 0);
        write_ledger(&rig.lead_usage, &[row("01A", "priced", "m", 10, 5, 0, 0)]);
        assert_eq!(src.spent_tokens(), 15);
        rig.unit_with("recon#1", &[row("01B", "priced", "m", 100, 50, 0, 0)]);
        assert_eq!(src.spent_tokens(), 15 + 150);
    }

    #[test]
    fn a_tokens_cap_below_the_folded_total_is_a_hard_stop() {
        let rig = Rig::new();
        write_ledger(
            &rig.lead_usage,
            &[row("01A", "priced", "m", 600, 100, 0, 0)],
        );
        rig.unit_with("recon#1", &[row("01B", "priced", "m", 300, 100, 0, 0)]);
        let src = rig.source(test_pricing());
        let started = Utc::now();
        let stage = |tokens: u64, soft_at: Option<f64>| {
            BudgetEnforcer::new(
                Budget {
                    tokens: Some(tokens),
                    soft_at,
                    ..Budget::default()
                },
                started,
            )
            .stage(&src, 0, started)
        };

        // 1100 billable tokens folded across the lead and the unit.
        assert_eq!(
            stage(1000, None),
            BudgetStage::Hard {
                dimension: "tokens".into()
            }
        );
        assert_eq!(
            stage(1100, None),
            BudgetStage::Hard {
                dimension: "tokens".into()
            }
        );
        assert_eq!(stage(1200, None), BudgetStage::Soft); // 1100/1200 >= 0.8
        assert_eq!(stage(1_000_000, None), BudgetStage::Ok);
    }

    #[test]
    fn a_usd_cap_trips_on_the_priced_spend() {
        let rig = Rig::new();
        // $2 in + $1 out = $3.00 on the lead.
        write_ledger(
            &rig.lead_usage,
            &[row("01A", "priced", "m", 1_000_000, 100_000, 0, 0)],
        );
        let src = rig.source(test_pricing());
        let started = Utc::now();
        let stage = |usd: f64| {
            BudgetEnforcer::new(
                Budget {
                    usd: Some(usd),
                    ..Budget::default()
                },
                started,
            )
            .stage(&src, 0, started)
        };
        assert_eq!(
            stage(3.0),
            BudgetStage::Hard {
                dimension: "usd".into()
            }
        );
        assert_eq!(stage(100.0), BudgetStage::Ok);
    }

    #[test]
    fn usd_priceability_follows_user_and_builtin_prices() {
        let none = PricingConfig::default();
        // The built-in table prices a known vendor model...
        assert!(usd_is_priceable(&none, "anthropic", "claude-sonnet-5-5"));
        // ...but not a mock / private model.
        assert!(!usd_is_priceable(&none, "mock", "mock-1"));
        assert!(!usd_is_priceable(&none, "priced", "m"));
        // A user entry prices it, a named account resolves to its vendor's table.
        assert!(usd_is_priceable(&test_pricing(), "priced", "m"));
        let mut acct = PricingConfig::default();
        acct.provider_kinds
            .insert("anthropic-work".into(), "anthropic".into());
        assert!(usd_is_priceable(
            &acct,
            "anthropic-work",
            "claude-sonnet-5-5"
        ));
        // An agent-level fallback does not make a MODEL priceable (the fold is
        // keyed by model, not agent).
        let mut agent_only = PricingConfig::default();
        agent_only
            .agents
            .insert("lead".into(), ModelPricing::default());
        assert!(!usd_is_priceable(&agent_only, "mock", "mock-1"));
    }
}
