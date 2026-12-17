//! Per-model and per-agent USD pricing for token usage. Consumed by
//! `rupu usage` and `rupu workflow runs` to convert token counts into
//! a dollar figure.
//!
//! Layered into the global+project config under `[pricing]`. Three
//! lookup tiers (resolved in `rupu-cli::pricing`):
//!
//! 1. User-supplied `[pricing.<provider>."<model>"]` — wins.
//! 2. Built-in defaults table baked into the CLI for major models.
//! 3. User-supplied `[pricing.agents.<agent-name>]` — fallback when
//!    no model-level price is known. This is the hatch the user opens
//!    when they're running on a private / internal endpoint that has
//!    no public pricing.
//!
//! Prices are denominated in USD per million tokens — the format
//! Anthropic, OpenAI, and Google all publish on their pricing pages.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Top-level `[pricing]` section.
///
/// `models` is keyed first by provider id (`anthropic`, `openai`,
/// `google`, …) then by model id. `agents` is keyed by agent name and
/// is consulted only when no model-level entry matches the run's
/// `(provider, model)` pair.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PricingConfig {
    // `deny_unknown_fields` cannot coexist with `flatten` — provider
    // names are dynamic (`[pricing.anthropic.…]`, `[pricing.openai.…]`)
    // so we accept any top-level key under `[pricing]` and only reject
    // unknown fields inside the leaf `ModelPricing` structs.
    #[serde(flatten)]
    pub models: BTreeMap<String, BTreeMap<String, ModelPricing>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, ModelPricing>,
    /// Named provider account → vendor kind, e.g. `openai-oracle` →
    /// `openai`, taken from `[providers.<name>].kind`. Runs record the
    /// ACCOUNT name as their provider, which is not a vendor key, so the
    /// price lookup follows it here to reach the vendor's table. Not part
    /// of the `[pricing]` TOML: `Config::attach_provider_kinds` fills it
    /// after every load. Accounts without a `kind` are the vendor
    /// themselves and are absent from this map.
    #[serde(skip)]
    pub provider_kinds: BTreeMap<String, String>,
}

/// USD per million tokens for one model (or one agent's fallback
/// price). `cached_input_per_mtok` and `cache_write_per_mtok` are
/// optional — some vendors don't charge separately for cache hits or
/// writes, so leaving either absent makes the cost calculator treat those
/// tokens as fully-priced input.
///
/// These are LIST prices: every figure rupu derives from them is a
/// list-price estimate, not a bill (batch/flex discounts, regional uplifts
/// and negotiated rates are not modeled).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelPricing {
    /// USD per million input tokens.
    pub input_per_mtok: f64,
    /// USD per million output tokens.
    pub output_per_mtok: f64,
    /// USD per million cached-input tokens. When `None`, cached tokens
    /// are billed at the full `input_per_mtok` rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_mtok: Option<f64>,
    /// USD per million cache-WRITE tokens (prompt-cache creation) at the
    /// vendor's SHORT cache lifetime (Anthropic's 5-minute TTL, OpenAI's
    /// 30-minute one). When `None`, cache writes are billed at the full
    /// `input_per_mtok` rate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_mtok: Option<f64>,
    /// USD per million cache-write tokens at the vendor's LONG cache
    /// lifetime (Anthropic's 1-hour TTL, OpenAI's 12-hour one). When
    /// `None`, long-lifetime writes fall back to `cache_write_per_mtok`
    /// (and the cost is marked partial when any were reported).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_long_per_mtok: Option<f64>,
    /// The long-context tier: a request whose input (cache reads and
    /// writes included) is ABOVE `above_input_tokens` is priced, whole, at
    /// these rates. TOML: `[pricing.<provider>."<model>".long_context]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContextTier>,
}

/// The rates a model charges for a request past its long-context boundary.
/// The whole request moves tier, not just the tokens past the boundary.
/// Unset cache rates fall back to this tier's `input_per_mtok`, the same
/// rule as the standard tier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LongContextTier {
    /// The boundary: a request with MORE input tokens than this is long.
    pub above_input_tokens: u64,
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_long_per_mtok: Option<f64>,
}

/// Which of a model's rate tiers a request is priced at.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PriceTier {
    #[default]
    Standard,
    /// Past the model's long-context boundary.
    Long,
}

/// Token counts of one call, or of a bucket of calls priced at one tier.
///
/// `input` is the WHOLE prompt; `cached` (reads) and `cache_write` (writes)
/// are disjoint subsets of it, and `cache_write_long` is the share of
/// `cache_write` written at the vendor's long cache lifetime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallTokens {
    pub input: u64,
    /// Billable output (reasoning already folded in).
    pub output: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub cache_write_long: u64,
}

impl CallTokens {
    pub fn add(&mut self, o: &CallTokens) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cached = self.cached.saturating_add(o.cached);
        self.cache_write = self.cache_write.saturating_add(o.cache_write);
        self.cache_write_long = self.cache_write_long.saturating_add(o.cache_write_long);
    }

    /// `self - o`, clamped at zero per field (the standard-tier remainder of
    /// a bucket once its long-tier share is taken out).
    pub fn minus(&self, o: &CallTokens) -> CallTokens {
        CallTokens {
            input: self.input.saturating_sub(o.input),
            output: self.output.saturating_sub(o.output),
            cached: self.cached.saturating_sub(o.cached),
            cache_write: self.cache_write.saturating_sub(o.cache_write),
            cache_write_long: self.cache_write_long.saturating_sub(o.cache_write_long),
        }
    }

    pub fn is_zero(&self) -> bool {
        *self == CallTokens::default()
    }
}

/// A priced bucket: the USD estimate and whether some of it could not be
/// priced exactly (the figure is then a lower bound or a best guess).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PricedCost {
    pub usd: f64,
    pub partial: bool,
}

/// A bucket of calls as a usage fold keeps it, for [`ModelPricing::cost_bucket`]:
/// every call's tokens, the share of them from calls the fold classified as
/// long-context, and what the classification was made with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TieredBucket {
    /// Every call in the bucket.
    pub all: CallTokens,
    /// The calls whose input was above `boundary` (a subset of `all`).
    pub long: CallTokens,
    /// The long-context boundary the fold classified calls with
    /// ([`crate::pricing::long_context_boundary`], built-in and
    /// config-independent); `None` = no call was classified long.
    pub boundary: Option<u64>,
    /// The largest single call's input in the bucket; `None` = unknown (a
    /// bucket built from stored totals), taken as `all.input`.
    pub max_call_input: Option<u64>,
    /// Calls whose provider did not say how many tokens they wrote to its
    /// prompt cache (they are priced as plain input).
    pub cache_write_unreported_calls: u64,
}

/// The concrete rates one tier charges, unset cache rates still unset.
#[derive(Debug, Clone, Copy)]
struct Rates {
    input: f64,
    output: f64,
    cached: Option<f64>,
    write: Option<f64>,
    write_long: Option<f64>,
}

impl Rates {
    fn cost(&self, t: &CallTokens) -> PricedCost {
        let cached = t.cached.min(t.input);
        let write = t.cache_write.min(t.input - cached);
        let write_long = t.cache_write_long.min(write);
        let write_short = write - write_long;
        let uncached = t.input - cached - write;
        let read_rate = self.cached.unwrap_or(self.input);
        let write_rate = self.write.unwrap_or(self.input);
        // A long-lifetime write with no long rate falls back to the short
        // write rate — an under-estimate when the vendor charges more for it.
        let write_long_rate = self.write_long.unwrap_or(write_rate);
        let partial = write_long > 0 && self.write_long.is_none() && self.write.is_some();
        PricedCost {
            usd: (uncached as f64 * self.input
                + cached as f64 * read_rate
                + write_short as f64 * write_rate
                + write_long as f64 * write_long_rate
                + t.output as f64 * self.output)
                / 1_000_000.0,
            partial,
        }
    }
}

impl ModelPricing {
    fn rates(&self, tier: PriceTier) -> Rates {
        match (tier, self.long_context) {
            (PriceTier::Long, Some(l)) => Rates {
                input: l.input_per_mtok,
                output: l.output_per_mtok,
                cached: l.cached_input_per_mtok,
                write: l.cache_write_per_mtok,
                write_long: l.cache_write_long_per_mtok,
            },
            _ => Rates {
                input: self.input_per_mtok,
                output: self.output_per_mtok,
                cached: self.cached_input_per_mtok,
                write: self.cache_write_per_mtok,
                write_long: self.cache_write_long_per_mtok,
            },
        }
    }

    /// The tier ONE call is priced at: long when its input is above this
    /// price's long-context boundary.
    pub fn tier_for_input(&self, input_tokens: u64) -> PriceTier {
        match self.long_context {
            Some(l) if input_tokens > l.above_input_tokens => PriceTier::Long,
            _ => PriceTier::Standard,
        }
    }

    /// Price ONE call: the tier comes from that call's own input.
    pub fn cost_usd_call(&self, call: &CallTokens) -> PricedCost {
        self.rates(self.tier_for_input(call.input)).cost(call)
    }

    /// Price a bucket of calls that were ALL priced at `tier` (a fold
    /// already split by tier). With no long tier configured, `Long` prices
    /// at the standard rates.
    pub fn cost_usd_tier(&self, tier: PriceTier, bucket: &CallTokens) -> PricedCost {
        self.rates(tier).cost(bucket)
    }

    /// Price a usage bucket a fold split by tier (see [`TieredBucket`]).
    ///
    /// The fold classified each call with the BUILT-IN boundary, so a price
    /// whose own long-context boundary matches it prices the two shares at
    /// their tiers exactly. A price with no long tier (say a flat user
    /// override) prices every call at its standard rates. When the
    /// boundaries differ the split can't be redone from sums: the shares
    /// are priced as the fold split them, and the result is `partial`
    /// unless no call in the bucket could have crossed either boundary.
    ///
    /// Also `partial` when a call's cache writes went unreported on a model
    /// that bills writes separately, or a long-lifetime write had no rate.
    pub fn cost_bucket(&self, b: &TieredBucket) -> PricedCost {
        let price_boundary = self.long_context.map(|l| l.above_input_tokens);
        let mut partial = false;
        let (standard, long) = match price_boundary {
            None => (b.all, CallTokens::default()),
            Some(pb) => {
                if Some(pb) != b.boundary {
                    let max_call = b.max_call_input.unwrap_or(b.all.input);
                    let lowest = b.boundary.map_or(pb, |fb| fb.min(pb));
                    partial = max_call > lowest;
                }
                (b.all.minus(&b.long), b.long)
            }
        };
        let s = self.cost_usd_tier(PriceTier::Standard, &standard);
        let l = if long.is_zero() {
            PricedCost::default()
        } else {
            self.cost_usd_tier(PriceTier::Long, &long)
        };
        let write_billed = self.cache_write_per_mtok.is_some()
            || self
                .long_context
                .is_some_and(|l| l.cache_write_per_mtok.is_some());
        PricedCost {
            usd: s.usd + l.usd,
            partial: partial
                || s.partial
                || l.partial
                || (b.cache_write_unreported_calls > 0 && write_billed),
        }
    }

    /// Compute the USD cost for one (input, output, cached, cache-write)
    /// tuple at the STANDARD rates — i.e. a bucket already known to hold
    /// only standard-tier calls (or a price with no long-context tier). A
    /// single call should go through [`cost_usd_call`](Self::cost_usd_call),
    /// which picks its tier.
    ///
    /// `input_tokens` is the WHOLE prompt, and `cached_tokens` (cache
    /// reads) and `cache_write_tokens` (cache creations) are two disjoint
    /// SUBSETS of it — the convention all three major vendors use
    /// (Anthropic prompt caching, OpenAI `cached_tokens` /
    /// `cache_write_tokens`, Gemini context-cache reads). Anthropic's wire
    /// format reports the three counts separately, but the provider layer
    /// normalizes them upstream so `input_tokens` already includes reads
    /// and writes (see `rupu_providers::anthropic::AnthropicWireUsage`).
    /// Uncached input is therefore `input - cached - cache_write`, and the
    /// formula is:
    ///
    /// ```text
    /// cost = (input - cached - cache_write) * input_per_mtok       / 1e6
    ///      + cached                         * cached_per_mtok      / 1e6
    ///      + cache_write                    * cache_write_per_mtok / 1e6
    ///      + output                         * output_per_mtok      / 1e6
    /// ```
    ///
    /// When `cached_input_per_mtok` or `cache_write_per_mtok` is unset,
    /// those tokens fall back to the full input rate: an over-estimate for
    /// unset reads, and the exact bill for a vendor with no separate write
    /// charge. (A user pricing Anthropic by hand should set both; the
    /// built-in Anthropic entries do.)
    ///
    /// Malformed reports are clamped, never negative: reads claim their
    /// share of `input` first (capped at `input`), writes then take at most
    /// what remains, and the uncached remainder is whatever is left.
    ///
    /// **`output_tokens` must already be the BILLABLE output** (I-48).
    ///
    /// Gemini reports "thinking" tokens (`thoughtsTokenCount`) *outside*
    /// `candidatesTokenCount`, but Google bills them at the output rate, and
    /// `gemini-2.5-pro` thinks by default — so ignoring them under-bills
    /// every default-config Gemini run, silently and with no `cost_partial`
    /// marker. The fold happens upstream, once, in `rupu-agent`'s runner
    /// (`billable_output_tokens = output_tokens + reasoning_tokens`), so the
    /// transcript's `output_tokens` and every downstream cost call already
    /// include reasoning.
    ///
    /// There is deliberately NO `cost_usd_with_reasoning` variant taking
    /// reasoning separately: every production caller sources `output_tokens`
    /// from the already-folded transcript, so such a function could only ever
    /// double-bill. The raw split stays visible on `Usage::reasoning_tokens`
    /// for anyone who needs it.
    pub fn cost_usd(
        &self,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: u64,
        cache_write_tokens: u64,
    ) -> f64 {
        self.cost_usd_tier(
            PriceTier::Standard,
            &CallTokens {
                input: input_tokens,
                output: output_tokens,
                cached: cached_tokens,
                cache_write: cache_write_tokens,
                cache_write_long: 0,
            },
        )
        .usd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_zero_when_no_tokens() {
        let p = ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: Some(0.30),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        assert_eq!(p.cost_usd(0, 0, 0, 0), 0.0);
    }

    #[test]
    fn cost_uncached_input_full_rate() {
        // 1M input @ $3/Mtok + 0 output = $3.
        let p = ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: Some(0.30),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        let c = p.cost_usd(1_000_000, 0, 0, 0);
        assert!((c - 3.0).abs() < 1e-9, "got {c}");
    }

    #[test]
    fn cost_cached_subset_uses_cached_rate() {
        // 1M total input, 800k of which is cached:
        // uncached = 200k @ $3/Mtok = $0.60
        // cached   = 800k @ $0.30/Mtok = $0.24
        // output   = 100k @ $15/Mtok = $1.50
        // total    = $2.34
        let p = ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: Some(0.30),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        let c = p.cost_usd(1_000_000, 100_000, 800_000, 0);
        assert!((c - 2.34).abs() < 1e-9, "got {c}");
    }

    #[test]
    fn cost_cached_falls_back_to_input_rate_when_unset() {
        // Same call, cached_input_per_mtok unset → cached billed
        // at full input rate. 1M input @ $3 + 100k output @ $15 = $4.50.
        let p = ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        let c = p.cost_usd(1_000_000, 100_000, 800_000, 0);
        assert!((c - 4.50).abs() < 1e-9, "got {c}");
    }

    #[test]
    fn cost_clamps_cached_above_input() {
        // Garbled input with cached > input shouldn't go negative on
        // uncached — clamp instead. (Defensive; real transcripts
        // shouldn't produce this.)
        let p = ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 0.0,
            cached_input_per_mtok: Some(0.30),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        // 100 input, 500 cached → uncached clamps to 0, cached clamps to 100.
        // cost = 100 * 0.30 / 1e6 = 0.00003
        let c = p.cost_usd(100, 0, 500, 0);
        assert!((c - 0.000_03).abs() < 1e-12, "got {c}");
    }

    #[test]
    fn cost_bills_reads_writes_and_uncached_separately() {
        let p = ModelPricing {
            input_per_mtok: 4.0,
            output_per_mtok: 20.0,
            cached_input_per_mtok: Some(0.20),
            cache_write_per_mtok: Some(5.0),
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        // 1M prompt = 700k read + 200k write + 100k uncached; 10k output.
        let c = p.cost_usd(1_000_000, 10_000, 700_000, 200_000);
        let want = 0.1 * 4.0 + 0.7 * 0.20 + 0.2 * 5.0 + 0.01 * 20.0;
        assert!((c - want).abs() < 1e-9, "{c} vs {want}");
    }

    #[test]
    fn write_rate_defaults_to_input_rate() {
        let p = ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        assert!((p.cost_usd(1_000_000, 0, 0, 1_000_000) - 3.0).abs() < 1e-9);
    }

    #[test]
    fn reads_plus_writes_exceeding_input_are_clamped() {
        let p = ModelPricing {
            input_per_mtok: 1.0,
            output_per_mtok: 0.0,
            cached_input_per_mtok: Some(0.1),
            cache_write_per_mtok: Some(1.25),
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        // Malformed report: read+write > input. Never negative uncached.
        let c = p.cost_usd(100, 0, 80, 80);
        assert!(c >= 0.0);
        // Reads claim their 80 first, writes get the remaining 20, and
        // nothing is left uncached: 80 * 0.1 + 20 * 1.25 = 33 (per 1e6).
        assert!((c - 33.0 / 1_000_000.0).abs() < 1e-15, "got {c}");
    }

    #[test]
    fn config_without_write_rate_still_deserializes_and_omits_it_on_write() {
        // User configs written before the cache-write field existed keep
        // parsing, and an unset write rate is not serialized back out.
        let p: ModelPricing =
            toml::from_str("input_per_mtok = 3.0\noutput_per_mtok = 15.0\n").unwrap();
        assert_eq!(p.cache_write_per_mtok, None);
        let out = toml::to_string(&p).unwrap();
        assert!(!out.contains("cache_write_per_mtok"), "{out}");

        let with: ModelPricing = toml::from_str(
            "input_per_mtok = 3.0\noutput_per_mtok = 15.0\ncache_write_per_mtok = 3.75\n",
        )
        .unwrap();
        assert_eq!(with.cache_write_per_mtok, Some(3.75));
    }

    #[test]
    fn deserializes_pricing_section_with_models_and_agents() {
        let toml_text = r#"
[anthropic."claude-sonnet-4-6"]
input_per_mtok = 3.0
output_per_mtok = 15.0
cached_input_per_mtok = 0.30

[openai."gpt-5"]
input_per_mtok = 1.25
output_per_mtok = 10.0

[agents.security-reviewer]
input_per_mtok = 3.0
output_per_mtok = 15.0
"#;
        let cfg: PricingConfig = toml::from_str(toml_text).unwrap();
        let sonnet = cfg
            .models
            .get("anthropic")
            .and_then(|m| m.get("claude-sonnet-4-6"))
            .copied()
            .unwrap();
        assert_eq!(sonnet.input_per_mtok, 3.0);
        assert_eq!(sonnet.output_per_mtok, 15.0);
        assert_eq!(sonnet.cached_input_per_mtok, Some(0.30));

        let gpt5 = cfg
            .models
            .get("openai")
            .and_then(|m| m.get("gpt-5"))
            .copied()
            .unwrap();
        assert_eq!(gpt5.cached_input_per_mtok, None);

        let agent = cfg.agents.get("security-reviewer").copied().unwrap();
        assert_eq!(agent.input_per_mtok, 3.0);
    }

    fn tiered() -> ModelPricing {
        ModelPricing {
            input_per_mtok: 10.0,
            output_per_mtok: 50.0,
            cached_input_per_mtok: Some(1.0),
            cache_write_per_mtok: Some(12.5),
            cache_write_long_per_mtok: Some(25.0),
            long_context: Some(LongContextTier {
                above_input_tokens: 272_000,
                input_per_mtok: 20.0,
                output_per_mtok: 75.0,
                cached_input_per_mtok: Some(2.0),
                cache_write_per_mtok: Some(25.0),
                cache_write_long_per_mtok: Some(50.0),
            }),
        }
    }

    fn call(input: u64, output: u64) -> CallTokens {
        CallTokens {
            input,
            output,
            ..CallTokens::default()
        }
    }

    #[test]
    fn a_call_at_the_boundary_is_standard_and_one_past_it_is_long() {
        let p = tiered();
        assert_eq!(p.tier_for_input(272_000), PriceTier::Standard);
        assert_eq!(p.tier_for_input(272_001), PriceTier::Long);
        let std = p.cost_usd_call(&call(272_000, 1_000)).usd;
        let long = p.cost_usd_call(&call(272_001, 1_000)).usd;
        assert!((std - (0.272 * 10.0 + 0.001 * 50.0)).abs() < 1e-9);
        assert!((long - (0.272_001 * 20.0 + 0.001 * 75.0)).abs() < 1e-9);
        // No long tier: one rate whatever the input.
        let flat = ModelPricing {
            long_context: None,
            ..tiered()
        };
        assert_eq!(flat.tier_for_input(10_000_000), PriceTier::Standard);
    }

    #[test]
    fn long_lifetime_writes_use_their_own_rate() {
        let p = tiered();
        let c = p
            .cost_usd_call(&CallTokens {
                input: 1_000_000,
                output: 0,
                cached: 0,
                cache_write: 1_000_000,
                cache_write_long: 400_000,
            })
            .usd;
        // Standard tier? No: 1M input is past the boundary — long rates.
        assert!((c - (0.6 * 25.0 + 0.4 * 50.0)).abs() < 1e-9, "{c}");
        let small = p
            .cost_usd_call(&CallTokens {
                input: 100_000,
                output: 0,
                cached: 0,
                cache_write: 100_000,
                cache_write_long: 40_000,
            })
            .usd;
        assert!(
            (small - (0.06 * 12.5 + 0.04 * 25.0)).abs() < 1e-9,
            "{small}"
        );
    }

    #[test]
    fn long_writes_without_a_long_rate_fall_back_and_are_partial() {
        let p = ModelPricing {
            cache_write_long_per_mtok: None,
            long_context: None,
            ..tiered()
        };
        let c = p.cost_usd_call(&CallTokens {
            input: 100,
            output: 0,
            cached: 0,
            cache_write: 100,
            cache_write_long: 100,
        });
        assert!(c.partial);
        assert!((c.usd - 100.0 * 12.5 / 1e6).abs() < 1e-12);
    }

    /// Two runs with the same 400,000 input / 7,000 output totals: two 200k
    /// calls vs a 300k call and a 100k call. A fold that prices sums misses
    /// the difference; a bucket split by tier does not.
    #[test]
    fn same_totals_split_differently_by_tier_price_differently() {
        let p = tiered();
        let even = [call(200_000, 3_500), call(200_000, 3_500)];
        let skew = [call(300_000, 3_500), call(100_000, 3_500)];
        let bucket = |calls: &[CallTokens]| {
            let mut b = TieredBucket {
                boundary: Some(272_000),
                ..TieredBucket::default()
            };
            for c in calls {
                b.all.add(c);
                if c.input > 272_000 {
                    b.long.add(c);
                }
                b.max_call_input = Some(b.max_call_input.unwrap_or(0).max(c.input));
            }
            b
        };
        let even_cost = p.cost_bucket(&bucket(&even));
        let skew_cost = p.cost_bucket(&bucket(&skew));
        let even_want = 0.4 * 10.0 + 0.007 * 50.0;
        let skew_want = 0.3 * 20.0 + 0.0035 * 75.0 + 0.1 * 10.0 + 0.0035 * 50.0;
        assert!((even_cost.usd - even_want).abs() < 1e-9, "{even_cost:?}");
        assert!((skew_cost.usd - skew_want).abs() < 1e-9, "{skew_cost:?}");
        assert!(!even_cost.partial && !skew_cost.partial);
        // And a bucket priced call by call agrees.
        let per_call: f64 = skew.iter().map(|c| p.cost_usd_call(c).usd).sum();
        assert!((per_call - skew_want).abs() < 1e-9);
    }

    #[test]
    fn a_configured_boundary_that_differs_from_the_builtin_one_is_partial() {
        let mut p = tiered();
        p.long_context.as_mut().unwrap().above_input_tokens = 128_000;
        let mut b = TieredBucket {
            boundary: Some(272_000),
            all: call(200_000, 0),
            max_call_input: Some(200_000),
            ..TieredBucket::default()
        };
        // 200k is long under the configured 128k boundary but the fold
        // classified with 272k: can't redo the split from sums.
        assert!(p.cost_bucket(&b).partial);
        // No call could cross either boundary: exact.
        b.all = call(100_000, 0);
        b.max_call_input = Some(100_000);
        let c = p.cost_bucket(&b);
        assert!(!c.partial);
        assert!((c.usd - 1.0).abs() < 1e-9);
        // Unknown per-call sizes (stored totals): the total bounds them.
        b.max_call_input = None;
        b.all = call(300_000, 0);
        assert!(p.cost_bucket(&b).partial);
    }

    #[test]
    fn a_flat_price_ignores_the_fold_split() {
        let flat = ModelPricing {
            long_context: None,
            ..tiered()
        };
        let b = TieredBucket {
            boundary: Some(272_000),
            all: call(300_000, 0),
            long: call(300_000, 0),
            max_call_input: Some(300_000),
            ..TieredBucket::default()
        };
        let c = flat.cost_bucket(&b);
        assert!(!c.partial);
        assert!((c.usd - 3.0).abs() < 1e-9);
    }

    #[test]
    fn unreported_cache_writes_mark_a_write_billed_model_partial_only() {
        let b = TieredBucket {
            all: call(1_000, 0),
            cache_write_unreported_calls: 1,
            ..TieredBucket::default()
        };
        assert!(tiered().cost_bucket(&b).partial);
        let no_write_rate = ModelPricing {
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
            ..tiered()
        };
        assert!(!no_write_rate.cost_bucket(&b).partial);
        // A reported zero is not unreported.
        let reported = TieredBucket {
            cache_write_unreported_calls: 0,
            ..b
        };
        assert!(!tiered().cost_bucket(&reported).partial);
    }

    #[test]
    fn long_context_round_trips_through_toml() {
        let p: ModelPricing = toml::from_str(
            r#"
input_per_mtok = 5.0
output_per_mtok = 30.0
cached_input_per_mtok = 0.5
cache_write_per_mtok = 6.25
cache_write_long_per_mtok = 12.5

[long_context]
above_input_tokens = 272000
input_per_mtok = 10.0
output_per_mtok = 45.0
cached_input_per_mtok = 1.0
"#,
        )
        .unwrap();
        let l = p.long_context.unwrap();
        assert_eq!(l.above_input_tokens, 272_000);
        assert_eq!(l.cached_input_per_mtok, Some(1.0));
        assert_eq!(l.cache_write_per_mtok, None);
        assert_eq!(p.cache_write_long_per_mtok, Some(12.5));
        let back: ModelPricing = toml::from_str(&toml::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        // Unknown keys inside the tier are refused.
        assert!(toml::from_str::<ModelPricing>(
            "input_per_mtok = 1.0\n[long_context]\nabove = 5\n"
        )
        .is_err());
        // Nested in a `[pricing]` section.
        let cfg: PricingConfig = toml::from_str(
            r#"
[openai-codex."gpt-5.6-sol"]
input_per_mtok = 5.0
output_per_mtok = 30.0

[openai-codex."gpt-5.6-sol".long_context]
above_input_tokens = 272000
input_per_mtok = 10.0
output_per_mtok = 45.0
"#,
        )
        .unwrap();
        assert!(cfg.models["openai-codex"]["gpt-5.6-sol"]
            .long_context
            .is_some());
    }
}
