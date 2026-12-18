//! USD price lookup for token usage.
//!
//! Three tiers, resolved in this order:
//!
//! 1. **User config** — `[pricing.<provider>."<model>"]` in
//!    `~/.rupu/config.toml` or `<repo>/.rupu/config.toml`.
//! 2. **Built-in defaults** — [`BUILTIN_PRICES`] below, updated as
//!    public vendor pricing changes. Acts as a sane out-of-the-box
//!    fallback so `rupu usage` reports cost without configuration.
//!    Built-in prices are **dated**: a vendor price change is an entry in
//!    [`DATED_BUILTIN_PRICES`] that applies to calls made on or after its
//!    date, so a past call keeps the price it was made at
//!    ([`lookup_at`]). User-configured prices are not dated.
//! 3. **Per-agent fallback** — `[pricing.agents.<agent-name>]`. The
//!    hatch the user opens for private / internal endpoints whose
//!    `(provider, model)` pair has no public price.
//!
//! Vendor pricing changes; treat the built-in table as a default and
//! override in config when accuracy matters. Provider keys match the
//! `ProviderId::auth_key()` strings the agent runtime stamps onto
//! `Event::RunStart` (`anthropic`, `openai-codex`, `google-gemini-cli`,
//! `google-antigravity`, `github-copilot`).

use std::sync::OnceLock;

use chrono::{NaiveDate, Utc};

use crate::{LongContextTier, ModelPricing, PricingConfig};

/// OpenAI's long-context boundary: a request with more input tokens than
/// this (cached included) bills whole at the model's long tier.
pub const OPENAI_LONG_CONTEXT_ABOVE: u64 = 272_000;

/// Claude Haiku 5.5's long-context boundary: a request whose prompt
/// (uncached input + cache reads + cache writes) is over this bills whole
/// at the long tier.
pub const ANTHROPIC_HAIKU_LONG_CONTEXT_ABOVE: u64 = 100_000;

/// Gemini 3.1 Pro's long-context boundary ("prompts > 200k"). Google does
/// not say whether 200k means 200,000 or 204,800, nor whether cached
/// tokens count; rupu takes 200,000 with cached tokens counted, like the
/// other vendors.
pub const GEMINI_PRO_LONG_CONTEXT_ABOVE: u64 = 200_000;

/// Gemini 3.6 / 3.8 Flash's introductory rate, through 2026-12-31 (and
/// what gemini-2.5-pro bills at from 2026-12-01, when it started routing to
/// gemini-3.8-flash).
const GEMINI_FLASH_INTRO_RATE: ModelPricing = ModelPricing {
    input_per_mtok: 0.75,
    output_per_mtok: 3.75,
    cached_input_per_mtok: Some(0.075),
    cache_write_per_mtok: None,
    cache_write_long_per_mtok: None,
    long_context: None,
};

/// Gemini 3.6 / 3.8 Flash's rate from 2027-01-01, double the introductory one.
const GEMINI_FLASH_LIST_RATE: ModelPricing = ModelPricing {
    input_per_mtok: 1.50,
    output_per_mtok: 7.50,
    cached_input_per_mtok: Some(0.15),
    ..GEMINI_FLASH_INTRO_RATE
};

/// gemini-3.5-flash-lite's rate (and gemini-2.5-flash's from 2026-12-01,
/// when it started routing to it).
const GEMINI_3_5_FLASH_LITE: ModelPricing = ModelPricing {
    input_per_mtok: 0.30,
    output_per_mtok: 2.50,
    cached_input_per_mtok: Some(0.03),
    cache_write_per_mtok: None,
    cache_write_long_per_mtok: None,
    long_context: None,
};

/// A Gemini 4 model's price from 2027-01-12, when its implicit cache writes
/// stop being free and bill at 1.25x input. The other rates are unchanged.
const fn gemini_4_paid_writes(input: f64, cached: f64, output: f64) -> ModelPricing {
    ModelPricing {
        input_per_mtok: input,
        output_per_mtok: output,
        cached_input_per_mtok: Some(cached),
        cache_write_per_mtok: Some(input * 1.25),
        cache_write_long_per_mtok: None,
        long_context: None,
    }
}

/// Built-in USD-per-million-tokens defaults for the major models: each
/// model's UNDATED price, which a call bills at unless a
/// [`DATED_BUILTIN_PRICES`] entry for the model took effect on or before
/// the call's date. Last reviewed: 2026-12-18, all three sections (and the
/// dated table), against
/// <https://developers.openai.com/api/docs/pricing>,
/// <https://platform.claude.com/docs/en/about-claude/pricing>, and
/// <https://ai.google.dev/gemini-api/docs/pricing>. Pricing drifts over
/// time — users with strict cost reporting needs should override in
/// config (user-configured prices are undated and win at every date).
///
/// Provider keys use the canonical `ProviderId::auth_key()` strings;
/// [`canonicalize_provider`] maps the friendly aliases users actually
/// write in agent frontmatter (`openai`, `gemini`, `copilot`, …) onto
/// these canonical keys before lookup.
pub const BUILTIN_PRICES: &[(&str, &str, ModelPricing)] = &[
    // ── Anthropic ─────────────────────────────────────────────────
    // First-party API rates from
    // https://platform.claude.com/docs/en/about-claude/pricing.
    // `cached_input_per_mtok` is the cache-READ (hit) rate.
    // Cache writes bill at 1.25x input for the 5-minute TTL and 2x input
    // for the 1-hour TTL (`cache_write_long_per_mtok`, read from the
    // reply's `cache_creation.ephemeral_1h_input_tokens`); `input_tokens`
    // is normalized to include reads and writes (see
    // `rupu_providers::anthropic::AnthropicWireUsage`). Long context is
    // included at standard rates on 4.6+ models, except Haiku 5.5 (its
    // `long_context` tier below). Batch discounts, Fast mode and the 1.1x
    // `inference_geo: "us"` uplift are not modeled.
    // Cache hits bill at 0.025x input on Fable/Mythos 5.2 and 5.1, 0.05x on
    // Opus 5.5 and Sonnet 5.5, and 0.1x on every other model.
    (
        "anthropic",
        "claude-opus-5-5",
        ModelPricing {
            input_per_mtok: 4.0,
            output_per_mtok: 20.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(5.0),
            cache_write_long_per_mtok: Some(8.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-sonnet-5-5",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.1),
            cache_write_per_mtok: Some(2.5),
            cache_write_long_per_mtok: Some(4.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-fable-5-2",
        ModelPricing {
            input_per_mtok: 8.0,
            output_per_mtok: 40.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(10.0),
            cache_write_long_per_mtok: Some(16.0),
            long_context: None,
        },
    ),
    // Limited availability (Cyber Verification Program).
    (
        "anthropic",
        "claude-mythos-5-2",
        ModelPricing {
            input_per_mtok: 8.0,
            output_per_mtok: 40.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(10.0),
            cache_write_long_per_mtok: Some(16.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-fable-5-1",
        ModelPricing {
            input_per_mtok: 10.0,
            output_per_mtok: 50.0,
            cached_input_per_mtok: Some(0.25),
            cache_write_per_mtok: Some(12.5),
            cache_write_long_per_mtok: Some(20.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-mythos-5-1",
        ModelPricing {
            input_per_mtok: 10.0,
            output_per_mtok: 50.0,
            cached_input_per_mtok: Some(0.25),
            cache_write_per_mtok: Some(12.5),
            cache_write_long_per_mtok: Some(20.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-fable-5",
        ModelPricing {
            input_per_mtok: 10.0,
            output_per_mtok: 50.0,
            cached_input_per_mtok: Some(1.0),
            cache_write_per_mtok: Some(12.5),
            cache_write_long_per_mtok: Some(20.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-mythos-5",
        ModelPricing {
            input_per_mtok: 10.0,
            output_per_mtok: 50.0,
            cached_input_per_mtok: Some(1.0),
            cache_write_per_mtok: Some(12.5),
            cache_write_long_per_mtok: Some(20.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-opus-5",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 25.0,
            cached_input_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(6.25),
            cache_write_long_per_mtok: Some(10.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-opus-4-8",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 25.0,
            cached_input_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(6.25),
            cache_write_long_per_mtok: Some(10.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-opus-4-7",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 25.0,
            cached_input_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(6.25),
            cache_write_long_per_mtok: Some(10.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-opus-4-6",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 25.0,
            cached_input_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(6.25),
            cache_write_long_per_mtok: Some(10.0),
            long_context: None,
        },
    ),
    // Deprecated 2026-11-23; retires 2027-01-22.
    (
        "anthropic",
        "claude-opus-4-5",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 25.0,
            cached_input_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(6.25),
            cache_write_long_per_mtok: Some(10.0),
            long_context: None,
        },
    ),
    // Retired on the first-party API (Opus 4.1 on 2026-08-05, Opus 4 on
    // 2026-06-15); the pricing page still lists their rates, kept for
    // historical runs.
    (
        "anthropic",
        "claude-opus-4-1",
        ModelPricing {
            input_per_mtok: 15.0,
            output_per_mtok: 75.0,
            cached_input_per_mtok: Some(1.5),
            cache_write_per_mtok: Some(18.75),
            cache_write_long_per_mtok: Some(30.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-opus-4",
        ModelPricing {
            input_per_mtok: 15.0,
            output_per_mtok: 75.0,
            cached_input_per_mtok: Some(1.5),
            cache_write_per_mtok: Some(18.75),
            cache_write_long_per_mtok: Some(30.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-sonnet-5",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(2.5),
            cache_write_long_per_mtok: Some(4.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-sonnet-4-6",
        ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: Some(0.3),
            cache_write_per_mtok: Some(3.75),
            cache_write_long_per_mtok: Some(6.0),
            long_context: None,
        },
    ),
    // Retired on the first-party API (Sonnet 4.5 on 2026-11-30, Sonnet 4 on
    // 2026-06-15); rates still listed, kept for historical runs.
    (
        "anthropic",
        "claude-sonnet-4-5",
        ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: Some(0.3),
            cache_write_per_mtok: Some(3.75),
            cache_write_long_per_mtok: Some(6.0),
            long_context: None,
        },
    ),
    (
        "anthropic",
        "claude-sonnet-4",
        ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: Some(0.3),
            cache_write_per_mtok: Some(3.75),
            cache_write_long_per_mtok: Some(6.0),
            long_context: None,
        },
    ),
    // Haiku 5.5 is the one tiered Claude model: a request whose prompt
    // (uncached input + cache reads + cache writes) is over 100,000 tokens
    // bills every category, output included, at the long rates.
    (
        "anthropic",
        "claude-haiku-5-5",
        ModelPricing {
            input_per_mtok: 0.1,
            output_per_mtok: 0.5,
            cached_input_per_mtok: Some(0.01),
            cache_write_per_mtok: Some(0.125),
            cache_write_long_per_mtok: Some(0.2),
            long_context: Some(LongContextTier {
                above_input_tokens: ANTHROPIC_HAIKU_LONG_CONTEXT_ABOVE,
                input_per_mtok: 0.5,
                output_per_mtok: 2.5,
                cached_input_per_mtok: Some(0.05),
                cache_write_per_mtok: Some(0.625),
                cache_write_long_per_mtok: Some(1.0),
            }),
        },
    ),
    (
        "anthropic",
        "claude-haiku-4-5",
        ModelPricing {
            input_per_mtok: 1.0,
            output_per_mtok: 5.0,
            cached_input_per_mtok: Some(0.1),
            cache_write_per_mtok: Some(1.25),
            cache_write_long_per_mtok: Some(2.0),
            long_context: None,
        },
    ),
    // Retired 2026-02-19 and gone from the pricing page; its last
    // published rate is kept for historical runs.
    // Haiku 3.5 keeps the older `claude-3-5-haiku-<YYYYMMDD>` id shape;
    // the compact date strips off before lookup.
    (
        "anthropic",
        "claude-3-5-haiku",
        ModelPricing {
            input_per_mtok: 0.8,
            output_per_mtok: 4.0,
            cached_input_per_mtok: Some(0.08),
            cache_write_per_mtok: Some(1.0),
            cache_write_long_per_mtok: Some(1.6),
            long_context: None,
        },
    ),
    // Retro-alias: legacy transcripts recorded Anthropic's served-model id
    // (`claude-mythos-preview`) for EVERY Claude request, collapsing
    // opus/sonnet/haiku into one unpriced line. New runs record the requested
    // model (priced correctly); this entry retro-prices the collapsed historical
    // data at the Opus 4.1-era flagship rate it was first approximated with.
    // Deliberately left at that figure: it is an approximation of historical
    // data, not a vendor price, and moving it would silently rewrite past
    // cost reports.
    (
        "anthropic",
        "claude-mythos-preview",
        ModelPricing {
            input_per_mtok: 15.0,
            output_per_mtok: 75.0,
            cached_input_per_mtok: Some(1.5),
            cache_write_per_mtok: Some(18.75),
            cache_write_long_per_mtok: Some(30.0),
            long_context: None,
        },
    ),
    // ── OpenAI ────────────────────────────────────────────────────
    // Standard-tier text rates from
    // https://developers.openai.com/api/docs/pricing (re-checked
    // 2026-12-17 for the 5.6 / 6 families). Above 272,000 input tokens
    // (cached included) the WHOLE request bills at the long-context tier:
    // 2x input / cached / cache write and 1.5x output on the 5.6+ and 6
    // families (`long_context` below; usage folds classify each call by
    // its own input). Cache writes (`input_tokens_details.
    // cache_write_tokens`) bill at 1.25x input for the 30-minute lifetime
    // and 2.5x for the 12-hour one (`cache_write_long_per_mtok`). Older
    // models below carry only their short-context rate. Batch and Flex
    // discounts and the Fast-mode uplift are not modeled.
    (
        "openai-codex",
        "gpt-6.3-astra",
        ModelPricing {
            input_per_mtok: 8.0,
            output_per_mtok: 40.0,
            cached_input_per_mtok: Some(0.4),
            cache_write_per_mtok: Some(10.0),
            cache_write_long_per_mtok: Some(20.0),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 16.0,
                output_per_mtok: 60.0,
                cached_input_per_mtok: Some(0.8),
                cache_write_per_mtok: Some(20.0),
                cache_write_long_per_mtok: Some(40.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-6.2-astra",
        ModelPricing {
            input_per_mtok: 8.0,
            output_per_mtok: 40.0,
            cached_input_per_mtok: Some(0.4),
            cache_write_per_mtok: Some(10.0),
            cache_write_long_per_mtok: Some(20.0),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 16.0,
                output_per_mtok: 60.0,
                cached_input_per_mtok: Some(0.8),
                cache_write_per_mtok: Some(20.0),
                cache_write_long_per_mtok: Some(40.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-6.2-sol",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.1),
            cache_write_per_mtok: Some(2.5),
            cache_write_long_per_mtok: Some(5.0),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 4.0,
                output_per_mtok: 15.0,
                cached_input_per_mtok: Some(0.2),
                cache_write_per_mtok: Some(5.0),
                cache_write_long_per_mtok: Some(10.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-6.1-sol",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.1),
            cache_write_per_mtok: Some(2.5),
            cache_write_long_per_mtok: Some(5.0),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 4.0,
                output_per_mtok: 15.0,
                cached_input_per_mtok: Some(0.2),
                cache_write_per_mtok: Some(5.0),
                cache_write_long_per_mtok: Some(10.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-6.1-terra",
        ModelPricing {
            input_per_mtok: 1.0,
            output_per_mtok: 5.0,
            cached_input_per_mtok: Some(0.05),
            cache_write_per_mtok: Some(1.25),
            cache_write_long_per_mtok: Some(2.5),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 2.0,
                output_per_mtok: 7.5,
                cached_input_per_mtok: Some(0.1),
                cache_write_per_mtok: Some(2.5),
                cache_write_long_per_mtok: Some(5.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-6-astra",
        ModelPricing {
            input_per_mtok: 10.0,
            output_per_mtok: 50.0,
            cached_input_per_mtok: Some(1.0),
            cache_write_per_mtok: Some(12.5),
            cache_write_long_per_mtok: Some(25.0),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 20.0,
                output_per_mtok: 75.0,
                cached_input_per_mtok: Some(2.0),
                cache_write_per_mtok: Some(25.0),
                cache_write_long_per_mtok: Some(50.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-6-sol",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(2.5),
            cache_write_long_per_mtok: Some(5.0),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 4.0,
                output_per_mtok: 15.0,
                cached_input_per_mtok: Some(0.4),
                cache_write_per_mtok: Some(5.0),
                cache_write_long_per_mtok: Some(10.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-6-luna",
        ModelPricing {
            input_per_mtok: 0.1,
            output_per_mtok: 0.5,
            cached_input_per_mtok: Some(0.01),
            cache_write_per_mtok: Some(0.125),
            cache_write_long_per_mtok: Some(0.25),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 0.2,
                output_per_mtok: 0.75,
                cached_input_per_mtok: Some(0.02),
                cache_write_per_mtok: Some(0.25),
                cache_write_long_per_mtok: Some(0.5),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-5.6-sol",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 30.0,
            cached_input_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(6.25),
            cache_write_long_per_mtok: Some(12.5),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 10.0,
                output_per_mtok: 45.0,
                cached_input_per_mtok: Some(1.0),
                cache_write_per_mtok: Some(12.5),
                cache_write_long_per_mtok: Some(25.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-5.6-terra",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 12.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(2.5),
            cache_write_long_per_mtok: Some(5.0),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 4.0,
                output_per_mtok: 18.0,
                cached_input_per_mtok: Some(0.4),
                cache_write_per_mtok: Some(5.0),
                cache_write_long_per_mtok: Some(10.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-5.6-luna",
        ModelPricing {
            input_per_mtok: 0.2,
            output_per_mtok: 1.2,
            cached_input_per_mtok: Some(0.02),
            cache_write_per_mtok: Some(0.25),
            cache_write_long_per_mtok: Some(0.5),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 0.4,
                output_per_mtok: 1.8,
                cached_input_per_mtok: Some(0.04),
                cache_write_per_mtok: Some(0.5),
                cache_write_long_per_mtok: Some(1.0),
            }),
        },
    ),
    // Daybreak cyber model: its max input is 272,000 tokens, so its
    // long-context tier is unreachable and is not modeled.
    // Daybreak Red, with model approval.
    (
        "openai-codex",
        "gpt-6-cyber",
        ModelPricing {
            input_per_mtok: 20.0,
            output_per_mtok: 100.0,
            cached_input_per_mtok: Some(2.0),
            cache_write_per_mtok: Some(25.0),
            cache_write_long_per_mtok: Some(50.0),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 40.0,
                output_per_mtok: 150.0,
                cached_input_per_mtok: Some(4.0),
                cache_write_per_mtok: Some(50.0),
                cache_write_long_per_mtok: Some(100.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-5.6-cyber",
        ModelPricing {
            input_per_mtok: 12.5,
            output_per_mtok: 75.0,
            cached_input_per_mtok: Some(1.25),
            cache_write_per_mtok: Some(15.625),
            cache_write_long_per_mtok: Some(31.25),
            long_context: None,
        },
    ),
    // Deprecated; retires 2027-02-01 (existing access only). No cache-write
    // or long-context rate is published.
    (
        "openai-codex",
        "gpt-5.5-cyber-preview",
        ModelPricing {
            input_per_mtok: 12.5,
            output_per_mtok: 75.0,
            cached_input_per_mtok: Some(1.25),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Daybreak aliases (deprecated, no shutdown date): `blue` currently
    // points at gpt-5.6-sol and `red` at
    // gpt-5.6-cyber. OpenAI re-points these as new Daybreak models ship, so
    // re-check them whenever the table is reviewed.
    (
        "openai-codex",
        "gpt-daybreak-blue-latest",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 30.0,
            cached_input_per_mtok: Some(0.5),
            cache_write_per_mtok: Some(6.25),
            cache_write_long_per_mtok: Some(12.5),
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 10.0,
                output_per_mtok: 45.0,
                cached_input_per_mtok: Some(1.0),
                cache_write_per_mtok: Some(12.5),
                cache_write_long_per_mtok: Some(25.0),
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-daybreak-red-latest",
        ModelPricing {
            input_per_mtok: 12.5,
            output_per_mtok: 75.0,
            cached_input_per_mtok: Some(1.25),
            cache_write_per_mtok: Some(15.625),
            cache_write_long_per_mtok: Some(31.25),
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-5.5",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 30.0,
            cached_input_per_mtok: Some(0.5),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 10.0,
                output_per_mtok: 45.0,
                cached_input_per_mtok: Some(1.0),
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
            }),
        },
    ),
    // Pro-tier models publish no cached-input rate; `None` bills cache hits
    // at the full input rate rather than inventing a discount.
    (
        "openai-codex",
        "gpt-5.5-pro",
        ModelPricing {
            input_per_mtok: 30.0,
            output_per_mtok: 180.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 60.0,
                output_per_mtok: 270.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
            }),
        },
    ),
    (
        "openai-codex",
        "gpt-5.4",
        ModelPricing {
            input_per_mtok: 2.5,
            output_per_mtok: 15.0,
            cached_input_per_mtok: Some(0.25),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 5.0,
                output_per_mtok: 22.5,
                cached_input_per_mtok: Some(0.5),
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
            }),
        },
    ),
    // gpt-5.4-mini/-nano, gpt-5.3-codex and chat-latest take at most 272,000
    // input tokens, so their long tier is unreachable; gpt-5.2/-pro and gpt-5.1
    // publish none.
    (
        "openai-codex",
        "gpt-5.4-mini",
        ModelPricing {
            input_per_mtok: 0.75,
            output_per_mtok: 4.50,
            cached_input_per_mtok: Some(0.075),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Deprecated; shuts down 2027-04-01.
    (
        "openai-codex",
        "gpt-5.4-nano",
        ModelPricing {
            input_per_mtok: 0.20,
            output_per_mtok: 1.25,
            cached_input_per_mtok: Some(0.02),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-5.4-pro",
        ModelPricing {
            input_per_mtok: 30.0,
            output_per_mtok: 180.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: Some(LongContextTier {
                above_input_tokens: OPENAI_LONG_CONTEXT_ABOVE,
                input_per_mtok: 60.0,
                output_per_mtok: 270.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
            }),
        },
    ),
    // Deprecated; shuts down 2027-04-01.
    (
        "openai-codex",
        "gpt-5.3-codex",
        ModelPricing {
            input_per_mtok: 1.75,
            output_per_mtok: 14.0,
            cached_input_per_mtok: Some(0.175),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-5.2",
        ModelPricing {
            input_per_mtok: 1.75,
            output_per_mtok: 14.0,
            cached_input_per_mtok: Some(0.175),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-5.2-pro",
        ModelPricing {
            input_per_mtok: 21.0,
            output_per_mtok: 168.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Deprecated; shuts down 2027-04-01.
    (
        "openai-codex",
        "gpt-5.1",
        ModelPricing {
            input_per_mtok: 1.25,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.125),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Shut down 2026-12-11 (gpt-5, -mini, -nano, -pro); last published
    // rates kept for historical runs.
    (
        "openai-codex",
        "gpt-5",
        ModelPricing {
            input_per_mtok: 1.25,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.125),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-5-mini",
        ModelPricing {
            input_per_mtok: 0.25,
            output_per_mtok: 2.0,
            cached_input_per_mtok: Some(0.025),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-5-nano",
        ModelPricing {
            input_per_mtok: 0.05,
            output_per_mtok: 0.40,
            cached_input_per_mtok: Some(0.005),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-5-pro",
        ModelPricing {
            input_per_mtok: 15.0,
            output_per_mtok: 120.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // The ChatGPT-tuned alias listed under "Specialized models".
    (
        "openai-codex",
        "chat-latest",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 30.0,
            cached_input_per_mtok: Some(0.50),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Search-specialized model.
    (
        "openai-codex",
        "gpt-5-search-api",
        ModelPricing {
            input_per_mtok: 1.25,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.125),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Deprecated; gpt-4.1, -mini, gpt-4o and -mini shut down 2027-01-14.
    (
        "openai-codex",
        "gpt-4.1",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cached_input_per_mtok: Some(0.50),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-4.1-mini",
        ModelPricing {
            input_per_mtok: 0.40,
            output_per_mtok: 1.60,
            cached_input_per_mtok: Some(0.10),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Shut down 2026-10-23.
    (
        "openai-codex",
        "gpt-4.1-nano",
        ModelPricing {
            input_per_mtok: 0.10,
            output_per_mtok: 0.40,
            cached_input_per_mtok: Some(0.025),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-4o",
        ModelPricing {
            input_per_mtok: 2.50,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(1.25),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // The original gpt-4o snapshot is priced differently from the bare id.
    // `lookup` tries the exact model string before date-stripping, so this
    // entry wins for that snapshot and every other dated gpt-4o falls back
    // to the `gpt-4o` row above.
    // Shut down 2026-10-23.
    (
        "openai-codex",
        "gpt-4o-2024-05-13",
        ModelPricing {
            input_per_mtok: 5.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "gpt-4o-mini",
        ModelPricing {
            input_per_mtok: 0.15,
            output_per_mtok: 0.60,
            cached_input_per_mtok: Some(0.075),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // o-series: o1, o1-pro, o3-mini and o4-mini shut down 2026-10-23, o3 and
    // o3-pro 2026-12-11; last published rates kept for historical runs.
    (
        "openai-codex",
        "o1",
        ModelPricing {
            input_per_mtok: 15.0,
            output_per_mtok: 60.0,
            cached_input_per_mtok: Some(7.50),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "o1-pro",
        ModelPricing {
            input_per_mtok: 150.0,
            output_per_mtok: 600.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "o3",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 8.0,
            cached_input_per_mtok: Some(0.50),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "o3-pro",
        ModelPricing {
            input_per_mtok: 20.0,
            output_per_mtok: 80.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "o3-mini",
        ModelPricing {
            input_per_mtok: 1.10,
            output_per_mtok: 4.40,
            cached_input_per_mtok: Some(0.55),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "openai-codex",
        "o4-mini",
        ModelPricing {
            input_per_mtok: 1.10,
            output_per_mtok: 4.40,
            cached_input_per_mtok: Some(0.275),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // ── Google Gemini ─────────────────────────────────────────────
    // Paid-tier standard rates from
    // https://ai.google.dev/gemini-api/docs/pricing, text modality. Only
    // Gemini 3.1 Pro has a prompt-size tier: above 200k it bills 2x input
    // and cached input and 1.5x output for the whole request
    // (`long_context` below); every other model has one flat rate.
    // Output rates already include thinking tokens, matching rupu's
    // billable-output fold. Gemini 3 and earlier bill no cache write.
    // Batch/Flex/Priority tiers and the per-hour cache storage charge are
    // not modeled. The `google-antigravity` provider serves these same
    // models and resolves against this section.
    // Gemini 4 caches implicitly only: reads bill at 0.05x input, and writes
    // have "no surcharge today" — they bill at the base input rate, which is
    // what an unset write rate means — until 2027-01-12, then 1.25x input
    // ([`DATED_BUILTIN_PRICES`]). No long-context tier is published.
    // Gemini's `usageMetadata` reports cache reads (`cachedContentTokenCount`,
    // mapped to `cached_tokens`) but no cache-write count
    // (<https://ai.google.dev/api/generate-content>, checked 2026-12-18), so
    // the provider records `cache_write_tokens: 0` with
    // `cache_write_unreported`, and written tokens bill as plain input inside
    // `input_tokens` — exact until 2027-01-12. From then a Gemini 4 cost
    // misses the writes' extra 0.25x input, and is marked partial (an
    // unreported write count on a model whose price sets a write rate).
    (
        "google-gemini-cli",
        "gemini-4-carbon",
        ModelPricing {
            input_per_mtok: 4.0,
            output_per_mtok: 20.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "google-gemini-cli",
        "gemini-4-neon",
        ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cached_input_per_mtok: Some(0.15),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "google-gemini-cli",
        "gemini-4-hydrogen",
        ModelPricing {
            input_per_mtok: 1.5,
            output_per_mtok: 7.5,
            cached_input_per_mtok: Some(0.075),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Gemini 3.6/3.8 Flash carry an introductory rate through 2026-12-31;
    // from 2027-01-01 they double to 1.50 / 7.50 / 0.15
    // ([`DATED_BUILTIN_PRICES`]).
    (
        "google-gemini-cli",
        "gemini-3.8-flash",
        GEMINI_FLASH_INTRO_RATE,
    ),
    // No longer in AI Studio; the endpoint routes to gemini-3.8-flash at a
    // rate Google does not state. Last published rate kept.
    (
        "google-gemini-cli",
        "gemini-3.7-flash",
        ModelPricing {
            input_per_mtok: 0.75,
            output_per_mtok: 3.75,
            cached_input_per_mtok: Some(0.075),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "google-gemini-cli",
        "gemini-3.6-flash",
        GEMINI_FLASH_INTRO_RATE,
    ),
    // No longer in AI Studio; the endpoint routes to gemini-3.6-flash at a
    // rate Google does not state. Last published rate kept.
    (
        "google-gemini-cli",
        "gemini-3.5-flash",
        ModelPricing {
            input_per_mtok: 1.50,
            output_per_mtok: 9.0,
            cached_input_per_mtok: Some(0.15),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "google-gemini-cli",
        "gemini-3.5-flash-lite",
        GEMINI_3_5_FLASH_LITE,
    ),
    (
        "google-gemini-cli",
        "gemini-3.1-pro-preview",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 12.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: Some(LongContextTier {
                above_input_tokens: GEMINI_PRO_LONG_CONTEXT_ABOVE,
                input_per_mtok: 4.0,
                output_per_mtok: 18.0,
                cached_input_per_mtok: Some(0.4),
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
            }),
        },
    ),
    (
        "google-gemini-cli",
        "gemini-3.1-pro-preview-customtools",
        ModelPricing {
            input_per_mtok: 2.0,
            output_per_mtok: 12.0,
            cached_input_per_mtok: Some(0.2),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: Some(LongContextTier {
                above_input_tokens: GEMINI_PRO_LONG_CONTEXT_ABOVE,
                input_per_mtok: 4.0,
                output_per_mtok: 18.0,
                cached_input_per_mtok: Some(0.4),
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
            }),
        },
    ),
    // Shuts down 2027-05-07.
    (
        "google-gemini-cli",
        "gemini-3.1-flash-lite",
        ModelPricing {
            input_per_mtok: 0.25,
            output_per_mtok: 1.50,
            cached_input_per_mtok: Some(0.025),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "google-gemini-cli",
        "gemini-3-flash-preview",
        ModelPricing {
            input_per_mtok: 0.50,
            output_per_mtok: 3.0,
            cached_input_per_mtok: Some(0.05),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    // Deprecated. From 2026-12-01 gemini-2.5-pro routes to gemini-3.8-flash
    // and bills at its rates, and gemini-2.5-flash to gemini-3.5-flash-lite
    // at its rates ([`DATED_BUILTIN_PRICES`]); these undated rows are their
    // last published rates, for the calls made before that.
    (
        "google-gemini-cli",
        "gemini-2.5-pro",
        ModelPricing {
            input_per_mtok: 1.25,
            output_per_mtok: 10.0,
            cached_input_per_mtok: Some(0.125),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "google-gemini-cli",
        "gemini-2.5-flash",
        ModelPricing {
            input_per_mtok: 0.30,
            output_per_mtok: 2.50,
            cached_input_per_mtok: Some(0.03),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
    (
        "google-gemini-cli",
        "gemini-2.5-flash-lite",
        ModelPricing {
            input_per_mtok: 0.10,
            output_per_mtok: 0.40,
            cached_input_per_mtok: Some(0.01),
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        },
    ),
];

/// Built-in prices that take effect on a date:
/// `(provider, model, from, price)`, `from` a UTC `YYYY-MM-DD`.
///
/// A call made on or after `from` (its UTC date) bills at `price`: of a
/// model's entries the newest whose `from` is on or before the call's date
/// wins, and a call before all of them bills at the model's undated
/// [`BUILTIN_PRICES`] row. Every model here has such a row, a model's
/// entries are in ascending `from` order, and an entry keeps its undated
/// row's long-context boundary ([`long_context_boundary`] is undated) — the
/// tests hold all three. User-configured `[pricing]` prices are undated and
/// win over these at every date.
///
/// Provider keys are canonical, like [`BUILTIN_PRICES`].
pub const DATED_BUILTIN_PRICES: &[(&str, &str, &str, ModelPricing)] = &[
    // ── Google Gemini ─────────────────────────────────────────────
    // Gemini 4 cache writes gain a surcharge: 1.25x input. Gemini reports no
    // cache-write count (see the undated Gemini 4 rows), so this write rate
    // prices nothing until the API reports one; meanwhile it marks a Gemini 4
    // cost partial.
    (
        "google-gemini-cli",
        "gemini-4-carbon",
        "2027-01-12",
        gemini_4_paid_writes(4.0, 0.2, 20.0),
    ),
    (
        "google-gemini-cli",
        "gemini-4-neon",
        "2027-01-12",
        gemini_4_paid_writes(3.0, 0.15, 15.0),
    ),
    (
        "google-gemini-cli",
        "gemini-4-hydrogen",
        "2027-01-12",
        gemini_4_paid_writes(1.5, 0.075, 7.5),
    ),
    // The Flash introductory rate ends.
    (
        "google-gemini-cli",
        "gemini-3.8-flash",
        "2027-01-01",
        GEMINI_FLASH_LIST_RATE,
    ),
    (
        "google-gemini-cli",
        "gemini-3.6-flash",
        "2027-01-01",
        GEMINI_FLASH_LIST_RATE,
    ),
    // Deprecated: from 2026-12-01 gemini-2.5-pro routes to gemini-3.8-flash
    // and bills at its rates — so it follows that model's own change too.
    (
        "google-gemini-cli",
        "gemini-2.5-pro",
        "2026-12-01",
        GEMINI_FLASH_INTRO_RATE,
    ),
    (
        "google-gemini-cli",
        "gemini-2.5-pro",
        "2027-01-01",
        GEMINI_FLASH_LIST_RATE,
    ),
    // Deprecated: from 2026-12-01 gemini-2.5-flash routes to
    // gemini-3.5-flash-lite and bills at its rates (the same figures as its
    // last published ones).
    (
        "google-gemini-cli",
        "gemini-2.5-flash",
        "2026-12-01",
        GEMINI_3_5_FLASH_LITE,
    ),
];

/// One parsed [`DATED_BUILTIN_PRICES`] entry.
#[derive(Debug, Clone, Copy)]
struct DatedPrice {
    provider: &'static str,
    model: &'static str,
    from: NaiveDate,
    price: ModelPricing,
}

/// [`DATED_BUILTIN_PRICES`], parsed once. An entry whose date does not
/// parse is left out (the tests refuse one).
fn dated_prices() -> &'static [DatedPrice] {
    static PARSED: OnceLock<Vec<DatedPrice>> = OnceLock::new();
    PARSED.get_or_init(|| {
        DATED_BUILTIN_PRICES
            .iter()
            .filter_map(|&(provider, model, from, price)| {
                Some(DatedPrice {
                    provider,
                    model,
                    from: parse_price_date(from)?,
                    price,
                })
            })
            .collect()
    })
}

/// A `YYYY-MM-DD` date of [`DATED_BUILTIN_PRICES`].
fn parse_price_date(s: &str) -> Option<NaiveDate> {
    let date = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    // Exactly `YYYY-MM-DD`: chrono alone would also take `2027-1-1`.
    (date.format("%Y-%m-%d").to_string() == s).then_some(date)
}

/// The dated built-in entry of the table row `(provider, model)` in effect
/// on `on`: the newest whose `from` is on or before it. `None` = the
/// undated row applies.
fn dated_in_effect(provider: &str, model: &str, on: NaiveDate) -> Option<&'static DatedPrice> {
    dated_prices()
        .iter()
        .filter(|d| d.provider == provider && d.model == model && d.from <= on)
        .max_by_key(|d| d.from)
}

/// Today's UTC date: what [`lookup`] prices at.
fn today() -> NaiveDate {
    Utc::now().date_naive()
}

/// Map a user-written provider name onto the canonical `ProviderId`
/// auth key. Agents in the wild say `openai` / `gemini` / `copilot`,
/// but `ProviderId::auth_key()` returns `openai-codex` /
/// `google-gemini-cli` / `github-copilot`. The built-in table uses the
/// canonical form, so we normalize at lookup.
fn canonicalize_provider(provider: &str) -> &str {
    match provider {
        "openai" => "openai-codex",
        "gemini" | "gemini-cli" => "google-gemini-cli",
        "antigravity" => "google-antigravity",
        "copilot" => "github-copilot",
        other => other,
    }
}

/// Strip a trailing date snapshot from a model id. Two vendor shapes:
/// OpenAI's `-YYYY-MM-DD` (`gpt-5-2025-08-07`) and Anthropic's compact
/// `-YYYYMMDD` (`claude-opus-4-1-20250805`). Users configure the bare
/// name in agents and the built-in price table keys on it. Returns the
/// original string when no date suffix matches.
fn strip_date_suffix(model: &str) -> &str {
    let bytes = model.as_bytes();
    // `-YYYY-MM-DD`: `-` + 4 digits + `-` + 2 digits + `-` + 2 digits.
    if bytes.len() >= 11 {
        let tail = &bytes[bytes.len() - 11..];
        let dashed = tail[0] == b'-'
            && tail[1..5].iter().all(|c| c.is_ascii_digit())
            && tail[5] == b'-'
            && tail[6..8].iter().all(|c| c.is_ascii_digit())
            && tail[8] == b'-'
            && tail[9..11].iter().all(|c| c.is_ascii_digit());
        if dashed {
            return &model[..model.len() - 11];
        }
    }
    // `-YYYYMMDD`: `-` + exactly 8 digits (the byte before the `-` must
    // not be a digit-run continuation — `-` + 9 digits is not a date).
    if bytes.len() >= 9 {
        let tail = &bytes[bytes.len() - 9..];
        let compact = tail[0] == b'-' && tail[1..].iter().all(|c| c.is_ascii_digit());
        if compact {
            return &model[..model.len() - 9];
        }
    }
    model
}

/// The model ids a price lookup tries, most specific first: as written,
/// with a `[<suffix>]` tag stripped (`claude-sonnet-4-6[1m]`), then with a
/// date snapshot stripped. Deduped.
fn model_candidates(model: &str) -> Vec<&str> {
    let no_tag = strip_model_tag(model);
    let no_date = strip_date_suffix(no_tag);
    let mut candidates: Vec<&str> = vec![model];
    if no_tag != model {
        candidates.push(no_tag);
    }
    if no_date != no_tag && no_date != model {
        candidates.push(no_date);
    }
    candidates
}

/// The long-context boundary of `(provider, model)` in the BUILT-IN table:
/// a call with more input tokens than this is priced at the model's long
/// tier. `None` = the model has no long tier there (or is unknown).
///
/// Deliberately config-independent: the usage folds classify every call
/// with it when they fold, and their result is cached process-wide and
/// shared by every customer, whose `[pricing]` may differ. A configured
/// price is held against it at price time
/// ([`ModelPricing::cost_bucket`]). The model resolves like [`lookup`]'s
/// built-in rung (alias providers canonicalized, tag and date stripped);
/// a provider that is no vendor key (a named account such as
/// `openai-oracle`, whose kind lives in config) falls back to the one
/// vendor whose table lists the model.
pub fn long_context_boundary(provider: &str, model: &str) -> Option<u64> {
    builtin_row(provider, model).and_then(|(_, _, p)| p.long_context.map(|l| l.above_input_tokens))
}

/// The dated built-in price period a call of `(provider, model)` made on
/// `on` (its UTC date) falls in: the `from` date of the
/// [`DATED_BUILTIN_PRICES`] entry it bills at, or `None` when it bills at
/// the model's undated [`BUILTIN_PRICES`] row (or the model has no built-in
/// price).
///
/// Config-independent for the same reason as [`long_context_boundary`],
/// and resolved the same way: the usage folds sort each call into its
/// period as they fold it, so a row summed over many calls can still price
/// each call at the price of its date ([`lookup_at`] with the period's
/// `from`, the undated remainder at a date before every entry). A
/// user-configured price is undated, so it prices every period alike.
pub fn price_period(provider: &str, model: &str, on: NaiveDate) -> Option<NaiveDate> {
    let (p, m, _) = builtin_row(provider, model)?;
    dated_in_effect(p, m, on).map(|d| d.from)
}

/// The undated [`BUILTIN_PRICES`] row `(provider, model)` resolves to,
/// config-independently: alias providers canonicalized, the model's tag and
/// date stripped, and a provider that is no vendor key (a named account,
/// whose kind lives in config) taken as the one vendor whose table lists
/// the model.
fn builtin_row(provider: &str, model: &str) -> Option<(&'static str, &'static str, ModelPricing)> {
    let candidates = model_candidates(model);
    let vendor = builtin_table_provider(canonicalize_provider(provider));
    let known_vendor = BUILTIN_PRICES.iter().any(|(p, _, _)| *p == vendor);
    for cand in &candidates {
        let hit = if known_vendor {
            BUILTIN_PRICES
                .iter()
                .find(|(p, m, _)| *p == vendor && m == cand)
        } else {
            let mut matches = BUILTIN_PRICES.iter().filter(|(_, m, _)| m == cand);
            match (matches.next(), matches.next()) {
                (Some(row), None) => Some(row),
                _ => None,
            }
        };
        if let Some(&(p, m, price)) = hit {
            return Some((p, m, price));
        }
    }
    None
}

/// Resolve a USD price for one `(provider, model, agent)` triple.
///
/// `provider` is whatever the run recorded: a vendor key (`anthropic`),
/// a friendly alias (`openai`), or a named account from
/// `[providers.<name>]` (`openai-oracle`). Accounts resolve to their
/// vendor through `cfg.provider_kinds`, and aliases to the canonical
/// `ProviderId` key through [`canonicalize_provider`].
///
/// Lookup order — first non-`None` wins:
///
/// 1. `cfg.models[<provider>][model]` (user-configured), trying the
///    provider as written, then its canonical form, then the account's
///    kind and the kind's canonical form — so a price keyed on the
///    account wins over one keyed on the vendor. Per provider, the model
///    is tried exact, then with a `[<suffix>]` tag stripped
///    (`claude-sonnet-4-6[1m]`), then with a date snapshot stripped.
/// 2. [`BUILTIN_PRICES`] for the canonical vendor key and the same model
///    candidates.
/// 3. `cfg.agents[agent]` (user-configured agent-level fallback)
///
/// Returns `None` when no tier yields a price; callers render that as
/// a placeholder (`—`) in the cost column.
///
/// The built-in rung is priced as of TODAY (UTC): this is the price of a
/// model in general — whether it is priced at all, a catalog's or a live
/// estimate's rate. A call that was made at a known time is priced with
/// [`lookup_at`]; the usage folds do that per call ([`price_period`]).
pub fn lookup(
    cfg: &PricingConfig,
    provider: &str,
    model: &str,
    agent: &str,
) -> Option<ModelPricing> {
    lookup_at(cfg, provider, model, agent, today())
}

/// [`lookup`] for a call made on `on` (its UTC date): the built-in rung
/// takes the [`DATED_BUILTIN_PRICES`] entry in effect that day, else the
/// undated row — so a date before every dated entry (`NaiveDate::MIN`)
/// gives the undated price. The user-configured rungs are undated and
/// answer the same at every date.
pub fn lookup_at(
    cfg: &PricingConfig,
    provider: &str,
    model: &str,
    agent: &str,
    on: NaiveDate,
) -> Option<ModelPricing> {
    // Most-specific first so an exact configured price always wins over a
    // date-stripped fallback.
    let candidates = model_candidates(model);

    // Provider keys to try, most specific first: as recorded, its
    // canonical form, then (for a named account) the account's kind
    // and the kind's canonical form. Deduped in order so a plain vendor
    // key is queried once.
    let kind = cfg.provider_kinds.get(provider).map(String::as_str);
    let mut providers: Vec<&str> = Vec::with_capacity(4);
    for prov in [
        Some(provider),
        Some(canonicalize_provider(provider)),
        kind,
        kind.map(canonicalize_provider),
    ]
    .into_iter()
    .flatten()
    {
        if !providers.contains(&prov) {
            providers.push(prov);
        }
    }
    // The built-in table is keyed on the canonical vendor: the kind's
    // canonical form when the provider is an account, else the
    // provider's own.
    let canon_vendor = canonicalize_provider(kind.unwrap_or(provider));

    // Tier 1: user-configured, per provider key, per model candidate.
    for prov in &providers {
        if let Some(per_provider) = cfg.models.get(*prov) {
            for cand in &candidates {
                if let Some(p) = per_provider.get(*cand) {
                    return Some(*p);
                }
            }
        }
    }

    // Tier 2: built-in table — keyed on the canonical vendor, at `on`.
    for cand in &candidates {
        if let Some(p) = builtin_lookup_on(canon_vendor, cand, on) {
            return Some(p);
        }
    }

    // Tier 3: user-configured agent-level fallback.
    cfg.agents.get(agent).copied()
}

/// Strip a trailing `[…]` tag from a model id. Used to collapse
/// context-extended variants (`claude-sonnet-4-6[1m]`) onto the base
/// model's price entry.
fn strip_model_tag(model: &str) -> &str {
    match model.rfind('[') {
        Some(i) if model.ends_with(']') => &model[..i],
        _ => model,
    }
}

/// Providers that publish no price list of their own but serve another
/// provider's models at that provider's list rates. Antigravity is the
/// Gemini models behind a different endpoint/quota.
fn builtin_table_provider(canon_provider: &str) -> &str {
    match canon_provider {
        "google-antigravity" => "google-gemini-cli",
        other => other,
    }
}

/// The undated built-in price of exactly `(provider, model)`.
fn builtin_lookup(provider: &str, model: &str) -> Option<ModelPricing> {
    let table_provider = builtin_table_provider(provider);
    BUILTIN_PRICES
        .iter()
        .find(|(p, m, _)| *p == table_provider && *m == model)
        .map(|(_, _, price)| *price)
}

/// The built-in price of exactly `(provider, model)` on `on`: the dated
/// entry in effect, else the undated row. A model needs an undated row to
/// be priced at all.
fn builtin_lookup_on(provider: &str, model: &str, on: NaiveDate) -> Option<ModelPricing> {
    let undated = builtin_lookup(provider, model)?;
    let table_provider = builtin_table_provider(provider);
    let dated = dated_in_effect(table_provider, model, on);
    Some(dated.map_or(undated, |d| d.price))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn empty_cfg() -> PricingConfig {
        PricingConfig::default()
    }

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    /// `(input, output, cached, cache write)` of a built-in price on `on`.
    fn rates_on(model: &str, on: &str) -> (f64, f64, Option<f64>, Option<f64>) {
        let p = lookup_at(&empty_cfg(), "google-gemini-cli", model, "any", day(on))
            .unwrap_or_else(|| panic!("{model} unpriced on {on}"));
        (
            p.input_per_mtok,
            p.output_per_mtok,
            p.cached_input_per_mtok,
            p.cache_write_per_mtok,
        )
    }

    #[test]
    fn flash_intro_rate_ends_on_2027_01_01() {
        for model in ["gemini-3.8-flash", "gemini-3.6-flash"] {
            assert_eq!(
                rates_on(model, "2026-12-31"),
                (0.75, 3.75, Some(0.075), None),
                "{model}"
            );
            assert_eq!(
                rates_on(model, "2027-01-01"),
                (1.50, 7.50, Some(0.15), None),
                "{model}"
            );
        }
        // 3.7 Flash has no published change: its last rate holds.
        assert_eq!(
            rates_on("gemini-3.7-flash", "2027-01-01"),
            (0.75, 3.75, Some(0.075), None)
        );
    }

    #[test]
    fn gemini_2_5_pro_follows_3_8_flash_from_2026_12_01() {
        let m = "gemini-2.5-pro";
        assert_eq!(rates_on(m, "2026-11-30"), (1.25, 10.0, Some(0.125), None));
        assert_eq!(rates_on(m, "2026-12-01"), (0.75, 3.75, Some(0.075), None));
        assert_eq!(rates_on(m, "2026-12-31"), (0.75, 3.75, Some(0.075), None));
        assert_eq!(rates_on(m, "2027-01-01"), (1.50, 7.50, Some(0.15), None));
        // And it is the 3.8 Flash price, whatever the date.
        for on in ["2026-12-01", "2026-12-31", "2027-01-01", "2030-06-01"] {
            assert_eq!(rates_on(m, on), rates_on("gemini-3.8-flash", on), "{on}");
        }
    }

    #[test]
    fn gemini_2_5_flash_bills_at_3_5_flash_lite_from_2026_12_01() {
        let m = "gemini-2.5-flash";
        assert_eq!(rates_on(m, "2026-11-30"), (0.30, 2.50, Some(0.03), None));
        assert_eq!(
            rates_on(m, "2026-12-01"),
            rates_on("gemini-3.5-flash-lite", "2026-12-01")
        );
        assert_eq!(price_period("gemini", m, day("2026-11-30")), None);
        assert_eq!(
            price_period("gemini", m, day("2026-12-01")),
            Some(day("2026-12-01"))
        );
    }

    #[test]
    fn gemini_4_cache_writes_bill_as_input_until_2027_01_12_then_1_25x_input() {
        for (model, input, cached, output, write) in [
            ("gemini-4-carbon", 4.0, 0.2, 20.0, 5.00),
            ("gemini-4-neon", 3.0, 0.15, 15.0, 3.75),
            ("gemini-4-hydrogen", 1.5, 0.075, 7.5, 1.875),
        ] {
            assert_eq!(
                rates_on(model, "2027-01-11"),
                (input, output, Some(cached), None),
                "{model}"
            );
            assert_eq!(
                rates_on(model, "2027-01-12"),
                (input, output, Some(cached), Some(write)),
                "{model}"
            );
            // A write costs the input rate ("no surcharge"), then 1.25x input.
            let write_call = crate::CallTokens {
                input: 1_000_000,
                cache_write: 1_000_000,
                ..Default::default()
            };
            let base = lookup_at(&empty_cfg(), "gemini", model, "a", day("2027-01-11")).unwrap();
            let paid = lookup_at(&empty_cfg(), "gemini", model, "a", day("2027-01-12")).unwrap();
            assert!(
                (base.cost_usd_call(&write_call).usd - input).abs() < 1e-12,
                "{model}"
            );
            assert!(
                (paid.cost_usd_call(&write_call).usd - 1.25 * input).abs() < 1e-12,
                "{model}"
            );
            // Gemini never reports a write count: exact before the
            // surcharge, partial from it.
            let unreported = crate::TieredBucket {
                all: crate::CallTokens {
                    input: 1_000_000,
                    ..Default::default()
                },
                cache_write_unreported_calls: 1,
                ..Default::default()
            };
            assert!(!base.cost_bucket(&unreported).partial, "{model}");
            assert!(paid.cost_bucket(&unreported).partial, "{model}");
        }
    }

    #[test]
    fn price_period_names_the_entry_in_effect() {
        let p = |provider, model, on| price_period(provider, model, day(on));
        assert_eq!(p("gemini", "gemini-2.5-pro", "2026-11-30"), None);
        assert_eq!(
            p("gemini", "gemini-2.5-pro", "2026-12-15"),
            Some(day("2026-12-01"))
        );
        assert_eq!(
            p("google-gemini-cli", "gemini-2.5-pro", "2027-03-01"),
            Some(day("2027-01-01"))
        );
        // Antigravity serves the Gemini table; a named account resolves to
        // the one vendor listing the model.
        assert_eq!(
            p("google-antigravity", "gemini-3.8-flash", "2027-01-01"),
            Some(day("2027-01-01"))
        );
        assert_eq!(
            p("gemini-work", "gemini-3.8-flash", "2027-01-01"),
            Some(day("2027-01-01"))
        );
        // Undated models and unknown ones have no period.
        assert_eq!(p("anthropic", "claude-sonnet-4-6", "2027-06-01"), None);
        assert_eq!(p("nobody", "no-model", "2027-06-01"), None);
    }

    #[test]
    fn lookup_is_priced_as_of_today() {
        let cfg = empty_cfg();
        for (provider, model, _, _) in DATED_BUILTIN_PRICES {
            assert_eq!(
                lookup(&cfg, provider, model, "a"),
                lookup_at(&cfg, provider, model, "a", Utc::now().date_naive()),
                "{model}"
            );
        }
    }

    #[test]
    fn user_config_overrides_a_dated_builtin_at_every_date() {
        let mut cfg = empty_cfg();
        let mine = ModelPricing {
            input_per_mtok: 9.0,
            output_per_mtok: 9.0,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
            cache_write_long_per_mtok: None,
            long_context: None,
        };
        cfg.models.insert(
            "google-gemini-cli".into(),
            BTreeMap::from([("gemini-2.5-pro".to_string(), mine)]),
        );
        for on in ["2026-11-30", "2026-12-01", "2027-01-01", "2030-01-01"] {
            assert_eq!(
                lookup_at(&cfg, "gemini", "gemini-2.5-pro", "a", day(on)),
                Some(mine),
                "{on}"
            );
        }
        // Another dated model is still priced by date.
        assert_eq!(
            lookup_at(&cfg, "gemini", "gemini-3.8-flash", "a", day("2027-01-01"))
                .unwrap()
                .input_per_mtok,
            1.50
        );
    }

    #[test]
    fn dated_table_is_well_formed() {
        let mut last: BTreeMap<(&str, &str), NaiveDate> = BTreeMap::new();
        for (provider, model, from, price) in DATED_BUILTIN_PRICES {
            let date = parse_price_date(from)
                .unwrap_or_else(|| panic!("{provider}/{model}: bad date {from:?}"));
            assert_eq!(date.format("%Y-%m-%d").to_string(), *from);
            // A model's entries are strictly ascending (no duplicate date).
            if let Some(prev) = last.insert((*provider, *model), date) {
                assert!(
                    prev < date,
                    "{provider}/{model}: {from} is not after the entry before it, {prev}"
                );
            }
            // Every dated model has an undated row, with the same
            // long-context boundary (which is classified undated).
            let undated = builtin_lookup(provider, model)
                .unwrap_or_else(|| panic!("{provider}/{model}: no undated row"));
            assert_eq!(
                price.long_context.map(|l| l.above_input_tokens),
                undated.long_context.map(|l| l.above_input_tokens),
                "{provider}/{model}"
            );
            let rates = [
                Some(price.input_per_mtok),
                Some(price.output_per_mtok),
                price.cached_input_per_mtok,
                price.cache_write_per_mtok,
                price.cache_write_long_per_mtok,
            ];
            for rate in rates.into_iter().flatten() {
                assert!(rate.is_finite() && rate >= 0.0, "{provider}/{model}");
            }
            if let Some(cached) = price.cached_input_per_mtok {
                assert!(cached <= price.input_per_mtok, "{provider}/{model}");
            }
        }
        assert_eq!(dated_prices().len(), DATED_BUILTIN_PRICES.len());
        // The parser takes nothing but `YYYY-MM-DD`.
        for bad in ["2027-1-01", "2027-02-30", "27-01-01", "2027/01/01", ""] {
            assert_eq!(parse_price_date(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_date_before_every_entry_gives_the_undated_row() {
        for (provider, model, _, _) in DATED_BUILTIN_PRICES {
            assert_eq!(
                lookup_at(&empty_cfg(), provider, model, "a", NaiveDate::MIN),
                builtin_lookup(provider, model),
                "{model}"
            );
        }
    }

    #[test]
    fn user_config_wins_over_builtin() {
        let mut cfg = empty_cfg();
        let mut anthro = BTreeMap::new();
        anthro.insert(
            "claude-sonnet-4-6".into(),
            ModelPricing {
                input_per_mtok: 99.0, // intentionally wrong vs. builtin
                output_per_mtok: 99.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        cfg.models.insert("anthropic".into(), anthro);

        let p = lookup(&cfg, "anthropic", "claude-sonnet-4-6", "any-agent").unwrap();
        assert_eq!(p.input_per_mtok, 99.0);
    }

    #[test]
    fn falls_through_to_builtin_when_no_user_entry() {
        let cfg = empty_cfg();
        let p = lookup(&cfg, "anthropic", "claude-sonnet-4-6", "any-agent").unwrap();
        assert_eq!(p.input_per_mtok, 3.0);
        assert_eq!(p.output_per_mtok, 15.0);
        assert_eq!(p.cached_input_per_mtok, Some(0.30));
    }

    #[test]
    fn falls_through_to_agent_when_no_model_match() {
        let mut cfg = empty_cfg();
        cfg.agents.insert(
            "private-reviewer".into(),
            ModelPricing {
                input_per_mtok: 5.0,
                output_per_mtok: 25.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        // Provider+model that nobody knows about → should hit agent rung.
        let p = lookup(&cfg, "internal-vllm", "llama-3-70b", "private-reviewer").unwrap();
        assert_eq!(p.input_per_mtok, 5.0);
    }

    #[test]
    fn returns_none_when_nothing_matches() {
        let cfg = empty_cfg();
        assert!(lookup(&cfg, "fake-provider", "fake-model", "fake-agent").is_none());
    }

    #[test]
    fn strips_context_tag_for_lookup() {
        // 1M-context variant should resolve via the base entry.
        let cfg = empty_cfg();
        let p = lookup(&cfg, "anthropic", "claude-sonnet-4-6[1m]", "any").unwrap();
        assert_eq!(p.input_per_mtok, 3.0);
    }

    #[test]
    fn user_exact_wins_over_user_stripped() {
        // If a user configures BOTH the suffixed and the bare name,
        // exact wins — they explicitly priced the long-context tier.
        let mut cfg = empty_cfg();
        let mut anthro = BTreeMap::new();
        anthro.insert(
            "claude-sonnet-4-6".into(),
            ModelPricing {
                input_per_mtok: 3.0,
                output_per_mtok: 15.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        anthro.insert(
            "claude-sonnet-4-6[1m]".into(),
            ModelPricing {
                input_per_mtok: 6.0,
                output_per_mtok: 22.5,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        cfg.models.insert("anthropic".into(), anthro);

        let p = lookup(&cfg, "anthropic", "claude-sonnet-4-6[1m]", "any").unwrap();
        assert_eq!(p.input_per_mtok, 6.0);
    }

    #[test]
    fn strip_model_tag_handles_no_tag() {
        assert_eq!(strip_model_tag("gpt-5"), "gpt-5");
    }

    #[test]
    fn strip_model_tag_only_strips_trailing_bracket() {
        // A bracket mid-string (unusual) shouldn't be misread.
        assert_eq!(strip_model_tag("foo[bar]baz"), "foo[bar]baz");
    }

    #[test]
    fn provider_alias_canonicalized_for_builtin_lookup() {
        // Agent files write `provider: openai`, but the built-in
        // table keys on `openai-codex`. The alias should resolve.
        let cfg = empty_cfg();
        let p = lookup(&cfg, "openai", "gpt-5", "any-agent").unwrap();
        assert_eq!(p.input_per_mtok, 1.25);

        // Dated: gemini-2.5-pro's own rate is the one before 2026-12-01.
        let before = day("2026-11-30");
        let g = lookup_at(&cfg, "gemini", "gemini-2.5-pro", "any-agent", before).unwrap();
        assert_eq!(g.input_per_mtok, 1.25);
    }

    #[test]
    fn dated_openai_model_resolves_to_base_price() {
        // OpenAI returns versioned model IDs in usage events.
        // `gpt-5-2025-08-07` should fall back to `gpt-5`.
        let cfg = empty_cfg();
        let p = lookup(&cfg, "openai", "gpt-5-2025-08-07", "any-agent").unwrap();
        assert_eq!(p.input_per_mtok, 1.25);
    }

    #[test]
    fn dated_anthropic_model_resolves_to_base_price() {
        let cfg = empty_cfg();
        let p = lookup(&cfg, "anthropic", "claude-sonnet-4-6-2026-01-15", "any").unwrap();
        assert_eq!(p.input_per_mtok, 3.0);
    }

    #[test]
    fn user_alias_provider_entry_wins_over_builtin() {
        // User wrote `[pricing.openai."gpt-5"]` in config — that
        // should win over the built-in `openai-codex.gpt-5` entry.
        let mut cfg = empty_cfg();
        let mut openai_user = BTreeMap::new();
        openai_user.insert(
            "gpt-5".into(),
            ModelPricing {
                input_per_mtok: 99.0,
                output_per_mtok: 99.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        cfg.models.insert("openai".into(), openai_user);

        let p = lookup(&cfg, "openai", "gpt-5", "any").unwrap();
        assert_eq!(p.input_per_mtok, 99.0);
    }

    #[test]
    fn strip_date_suffix_handles_no_date() {
        assert_eq!(strip_date_suffix("gpt-5"), "gpt-5");
        assert_eq!(strip_date_suffix("claude-sonnet-4-6"), "claude-sonnet-4-6");
        // Wrong-shape suffix: "-2025-X-07" → not a date, leave alone.
        assert_eq!(strip_date_suffix("gpt-5-2025-aa-07"), "gpt-5-2025-aa-07");
    }

    #[test]
    fn openai_current_generation_models_priced_from_builtin() {
        // Standard-tier short-context rates as published on
        // developers.openai.com/api/docs/pricing (reviewed 2026-09-04).
        let cfg = empty_cfg();
        let p = lookup(&cfg, "openai", "gpt-5.4", "any").unwrap();
        assert_eq!(p.input_per_mtok, 2.50);
        assert_eq!(p.output_per_mtok, 15.0);
        assert_eq!(p.cached_input_per_mtok, Some(0.25));

        let cyber = lookup(&cfg, "openai-codex", "gpt-5.6-cyber", "any").unwrap();
        assert_eq!(cyber.input_per_mtok, 12.50);
        assert_eq!(cyber.output_per_mtok, 75.0);
        assert_eq!(cyber.cached_input_per_mtok, Some(1.25));

        let o3 = lookup(&cfg, "openai", "o3", "any").unwrap();
        assert_eq!(o3.input_per_mtok, 2.0);
        assert_eq!(o3.output_per_mtok, 8.0);
        assert_eq!(o3.cached_input_per_mtok, Some(0.50));

        let mini = lookup(&cfg, "openai", "gpt-4.1-mini", "any").unwrap();
        assert_eq!(mini.input_per_mtok, 0.40);
        assert_eq!(mini.output_per_mtok, 1.60);
        assert_eq!(mini.cached_input_per_mtok, Some(0.10));
    }

    #[test]
    fn openai_pro_models_have_no_cached_input_discount() {
        // The pricing page shows no cached-input rate for the pro tier,
        // so cache hits bill at the full input rate rather than a
        // made-up discount.
        let cfg = empty_cfg();
        for model in [
            "gpt-5.5-pro",
            "gpt-5.4-pro",
            "gpt-5.2-pro",
            "gpt-5-pro",
            "o1-pro",
            "o3-pro",
        ] {
            let p = lookup(&cfg, "openai", model, "any").unwrap();
            assert_eq!(p.cached_input_per_mtok, None, "{model}");
            assert!(p.input_per_mtok > 0.0, "{model}");
        }
        let pro = lookup(&cfg, "openai", "gpt-5.5-pro", "any").unwrap();
        assert_eq!(pro.input_per_mtok, 30.0);
        assert_eq!(pro.output_per_mtok, 180.0);
    }

    #[test]
    fn dated_gpt4o_snapshot_keeps_its_own_price_over_date_strip() {
        // OpenAI prices `gpt-4o-2024-05-13` differently from the bare
        // `gpt-4o`. The exact dated entry must win; a snapshot the table
        // doesn't know (`gpt-4o-2024-08-06`) still falls back to `gpt-4o`.
        let cfg = empty_cfg();
        let snapshot = lookup(&cfg, "openai", "gpt-4o-2024-05-13", "any").unwrap();
        assert_eq!(snapshot.input_per_mtok, 5.0);
        assert_eq!(snapshot.output_per_mtok, 15.0);
        assert_eq!(snapshot.cached_input_per_mtok, None);

        let other = lookup(&cfg, "openai", "gpt-4o-2024-08-06", "any").unwrap();
        assert_eq!(other.input_per_mtok, 2.50);
    }

    #[test]
    fn daybreak_aliases_track_their_current_targets() {
        // `gpt-daybreak-blue-latest` → gpt-5.6-sol,
        // `gpt-daybreak-red-latest` → gpt-5.6-cyber (per the pricing page).
        let cfg = empty_cfg();
        let blue = lookup(&cfg, "openai", "gpt-daybreak-blue-latest", "any").unwrap();
        let sol = lookup(&cfg, "openai", "gpt-5.6-sol", "any").unwrap();
        assert_eq!(blue, sol);

        let red = lookup(&cfg, "openai", "gpt-daybreak-red-latest", "any").unwrap();
        let cyber = lookup(&cfg, "openai", "gpt-5.6-cyber", "any").unwrap();
        assert_eq!(red, cyber);
    }

    #[test]
    fn builtin_table_has_no_duplicate_keys_and_only_sane_rates() {
        let mut seen = std::collections::BTreeSet::new();
        for (provider, model, price) in BUILTIN_PRICES {
            assert!(
                seen.insert((*provider, *model)),
                "duplicate builtin price entry for {provider}/{model}"
            );
            let long = price.long_context;
            for (label, rate) in [
                ("input", Some(price.input_per_mtok)),
                ("output", Some(price.output_per_mtok)),
                ("cached", price.cached_input_per_mtok),
                ("cache write", price.cache_write_per_mtok),
                ("cache write long", price.cache_write_long_per_mtok),
                ("long input", long.map(|l| l.input_per_mtok)),
                ("long output", long.map(|l| l.output_per_mtok)),
                ("long cached", long.and_then(|l| l.cached_input_per_mtok)),
                (
                    "long cache write",
                    long.and_then(|l| l.cache_write_per_mtok),
                ),
                (
                    "long cache write long",
                    long.and_then(|l| l.cache_write_long_per_mtok),
                ),
            ] {
                if let Some(rate) = rate {
                    assert!(
                        rate.is_finite() && rate >= 0.0,
                        "{provider}/{model} {label} rate {rate} is not a sane price"
                    );
                }
            }
            if let Some(cached) = price.cached_input_per_mtok {
                assert!(
                    cached <= price.input_per_mtok,
                    "{provider}/{model} cached rate {cached} exceeds input rate {}",
                    price.input_per_mtok
                );
            }
        }
    }

    #[test]
    fn anthropic_current_generation_priced_from_builtin() {
        // Per platform.claude.com/docs/en/about-claude/pricing (reviewed
        // 2026-09-04). Opus 4.7 and Haiku 4.5 were previously carried at
        // the wrong tier's rate.
        let cfg = empty_cfg();
        let opus47 = lookup(&cfg, "anthropic", "claude-opus-4-7", "any").unwrap();
        assert_eq!(opus47.input_per_mtok, 5.0);
        assert_eq!(opus47.output_per_mtok, 25.0);
        assert_eq!(opus47.cached_input_per_mtok, Some(0.50));

        let haiku = lookup(&cfg, "anthropic", "claude-haiku-4-5", "any").unwrap();
        assert_eq!(haiku.input_per_mtok, 1.0);
        assert_eq!(haiku.output_per_mtok, 5.0);
        assert_eq!(haiku.cached_input_per_mtok, Some(0.10));

        let fable = lookup(&cfg, "anthropic", "claude-fable-5-1", "any").unwrap();
        assert_eq!(fable.input_per_mtok, 10.0);
        assert_eq!(fable.output_per_mtok, 50.0);
        assert_eq!(fable.cached_input_per_mtok, Some(0.25));

        let mythos5 = lookup(&cfg, "anthropic", "claude-mythos-5", "any").unwrap();
        assert_eq!(mythos5.input_per_mtok, 10.0);
        assert_eq!(mythos5.cached_input_per_mtok, Some(1.0));

        let sonnet5 = lookup(&cfg, "anthropic", "claude-sonnet-5", "any").unwrap();
        assert_eq!(sonnet5.input_per_mtok, 2.0);
        assert_eq!(sonnet5.output_per_mtok, 10.0);

        let opus55 = lookup(&cfg, "anthropic", "claude-opus-5-5", "any").unwrap();
        assert_eq!(opus55.input_per_mtok, 4.0);
        assert_eq!(opus55.output_per_mtok, 20.0);
        assert_eq!(opus55.cached_input_per_mtok, Some(0.20));
        assert_eq!(opus55.cache_write_per_mtok, Some(5.0));

        let sonnet55 = lookup(&cfg, "anthropic", "claude-sonnet-5-5", "any").unwrap();
        assert_eq!(sonnet55.input_per_mtok, 2.0);
        assert_eq!(sonnet55.output_per_mtok, 10.0);
        assert_eq!(sonnet55.cached_input_per_mtok, Some(0.10)); // 0.05x input
        assert_eq!(sonnet55.cache_write_per_mtok, Some(2.5));

        let opus41 = lookup(&cfg, "anthropic", "claude-opus-4-1", "any").unwrap();
        assert_eq!(opus41.input_per_mtok, 15.0);
        assert_eq!(opus41.output_per_mtok, 75.0);
    }

    #[test]
    fn every_builtin_anthropic_entry_bills_cache_writes_at_1_25x_and_2x_input() {
        // 5-minute-TTL cache writes bill at 1.25x the input rate and 1-hour
        // ones at 2x. A new Anthropic entry that forgets a write rate would
        // silently bill those writes low.
        let mut checked = 0;
        for (provider, model, price) in BUILTIN_PRICES {
            if *provider != "anthropic" {
                continue;
            }
            let write = price
                .cache_write_per_mtok
                .unwrap_or_else(|| panic!("anthropic/{model} has no cache-write rate"));
            assert!(
                (write - 1.25 * price.input_per_mtok).abs() < 1e-9,
                "anthropic/{model}: write {write} != 1.25 x input {}",
                price.input_per_mtok
            );
            let long = price
                .cache_write_long_per_mtok
                .unwrap_or_else(|| panic!("anthropic/{model} has no 1-hour write rate"));
            assert!(
                (long - 2.0 * price.input_per_mtok).abs() < 1e-9,
                "anthropic/{model}: 1-hour write {long} != 2 x input {}",
                price.input_per_mtok
            );
            checked += 1;
        }
        assert!(
            checked >= 20,
            "expected the full Anthropic section, saw {checked}"
        );
    }

    #[test]
    fn openai_write_rates_are_1_25x_and_2_5x_input_and_gemini_has_none() {
        // OpenAI bills cache writes at 1.25x input (30-minute lifetime) and
        // 2.5x (12-hour); entries that carry a write rate must carry both.
        // Gemini carries no undated write rate: Gemini 4's writes bill as
        // input until their dated entry.
        let mut openai_with_writes = 0;
        for (provider, model, price) in BUILTIN_PRICES {
            match *provider {
                "anthropic" => continue,
                "openai-codex" => {
                    let Some(w) = price.cache_write_per_mtok else {
                        continue;
                    };
                    openai_with_writes += 1;
                    assert!((w - 1.25 * price.input_per_mtok).abs() < 1e-9, "{model}");
                    let wl = price
                        .cache_write_long_per_mtok
                        .unwrap_or_else(|| panic!("{model}: no 12h write rate"));
                    assert!((wl - 2.5 * price.input_per_mtok).abs() < 1e-9, "{model}");
                }
                _ => assert_eq!(
                    price.cache_write_per_mtok, None,
                    "{provider}/{model} should not set a write rate"
                ),
            }
        }
        assert!(openai_with_writes >= 15, "saw {openai_with_writes}");
    }

    #[test]
    fn openai_long_context_tiers_double_input_and_1_5x_output() {
        // Every OpenAI long tier is 2x input, cached input and cache writes
        // and 1.5x output, past 272,000 input tokens.
        let mut tiered = Vec::new();
        for (provider, model, p) in BUILTIN_PRICES {
            if *provider != "openai-codex" {
                continue;
            }
            let Some(l) = p.long_context else { continue };
            tiered.push(*model);
            assert_eq!(l.above_input_tokens, 272_000, "{model}");
            assert!(
                (l.input_per_mtok - 2.0 * p.input_per_mtok).abs() < 1e-9,
                "{model}"
            );
            assert!(
                (l.output_per_mtok - 1.5 * p.output_per_mtok).abs() < 1e-9,
                "{model}"
            );
            let doubled = |long: Option<f64>, short: Option<f64>| match (long, short) {
                (Some(l), Some(s)) => (l - 2.0 * s).abs() < 1e-9,
                (None, None) => true,
                _ => false,
            };
            assert!(
                doubled(l.cached_input_per_mtok, p.cached_input_per_mtok),
                "{model}"
            );
            assert!(
                doubled(l.cache_write_per_mtok, p.cache_write_per_mtok),
                "{model}"
            );
            assert!(
                doubled(l.cache_write_long_per_mtok, p.cache_write_long_per_mtok),
                "{model}"
            );
        }
        for model in [
            "gpt-6.3-astra",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "gpt-6-astra",
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-6-cyber",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-daybreak-blue-latest",
            "gpt-5.5",
            "gpt-5.5-pro",
            "gpt-5.4",
            "gpt-5.4-pro",
        ] {
            assert!(tiered.contains(&model), "{model}: no long tier");
        }
        // These take at most 272,000 input tokens (the tier is unreachable)
        // or publish no tier.
        for model in [
            "gpt-5.6-cyber",
            "gpt-daybreak-red-latest",
            "gpt-5.5-cyber-preview",
            "gpt-5.4-mini",
            "gpt-5.3-codex",
            "gpt-5.2",
            "chat-latest",
        ] {
            assert!(!tiered.contains(&model), "{model}: unexpected long tier");
        }
    }

    #[test]
    fn haiku_5_5_reprices_a_whole_request_over_100k_tokens() {
        let haiku = builtin_lookup("anthropic", "claude-haiku-5-5").unwrap();
        let l = haiku.long_context.unwrap();
        assert_eq!(l.above_input_tokens, 100_000);
        assert_eq!(
            (l.input_per_mtok, l.output_per_mtok),
            (0.5, 2.5),
            "every category is repriced, output included"
        );
        assert_eq!(l.cached_input_per_mtok, Some(0.05));
        assert_eq!(l.cache_write_per_mtok, Some(0.625));
        assert_eq!(l.cache_write_long_per_mtok, Some(1.0));
        // Cache reads count toward the prompt: 60k uncached + 41k read is
        // over the boundary.
        let call = |input, cached| crate::CallTokens {
            input,
            output: 1_000,
            cached,
            cache_write: 0,
            cache_write_long: 0,
        };
        let at = haiku.cost_usd_call(&call(100_000, 40_000));
        let above = haiku.cost_usd_call(&call(101_000, 41_000));
        assert!(
            (at.usd - (60_000.0 * 0.10 + 40_000.0 * 0.01 + 1_000.0 * 0.50) / 1e6).abs() < 1e-12
        );
        assert!(
            (above.usd - (60_000.0 * 0.50 + 41_000.0 * 0.05 + 1_000.0 * 2.50) / 1e6).abs() < 1e-12
        );
        // No other Claude model is tiered.
        for (provider, model, p) in BUILTIN_PRICES {
            if *provider == "anthropic" && *model != "claude-haiku-5-5" {
                assert_eq!(p.long_context, None, "{model}");
            }
        }
    }

    #[test]
    fn gemini_3_1_pro_is_the_one_tiered_gemini_model() {
        for model in [
            "gemini-3.1-pro-preview",
            "gemini-3.1-pro-preview-customtools",
        ] {
            let l = builtin_lookup("google-gemini-cli", model)
                .unwrap()
                .long_context
                .unwrap_or_else(|| panic!("{model}: no tier"));
            assert_eq!(l.above_input_tokens, 200_000);
            assert_eq!((l.input_per_mtok, l.output_per_mtok), (4.0, 18.0));
            assert_eq!(l.cached_input_per_mtok, Some(0.4));
            assert_eq!(l.cache_write_per_mtok, None);
        }
        for (provider, model, p) in BUILTIN_PRICES {
            if *provider == "google-gemini-cli" && !model.starts_with("gemini-3.1-pro-preview") {
                assert_eq!(p.long_context, None, "{model}");
            }
        }
    }

    #[test]
    fn the_rate_sheet_models_are_priced() {
        let cfg = empty_cfg();
        for (provider, model, input, cached, output) in [
            ("anthropic", "claude-fable-5-2", 8.0, Some(0.2), 40.0),
            ("anthropic", "claude-mythos-5-2", 8.0, Some(0.2), 40.0),
            ("anthropic", "claude-sonnet-5-5", 2.0, Some(0.1), 10.0),
            ("openai", "gpt-6.3-astra", 8.0, Some(0.4), 40.0),
            ("openai", "gpt-6.2-sol", 2.0, Some(0.1), 10.0),
            ("openai", "gpt-6.1-terra", 1.0, Some(0.05), 5.0),
            ("openai", "gpt-6-luna", 0.1, Some(0.01), 0.5),
            ("openai", "gpt-6-cyber", 20.0, Some(2.0), 100.0),
            ("openai", "gpt-5.5-cyber-preview", 12.5, Some(1.25), 75.0),
            ("openai", "gpt-5-search-api", 1.25, Some(0.125), 10.0),
            ("gemini", "gemini-4-carbon", 4.0, Some(0.2), 20.0),
            ("gemini", "gemini-4-neon", 3.0, Some(0.15), 15.0),
            ("gemini", "gemini-4-hydrogen", 1.5, Some(0.075), 7.5),
        ] {
            let p = lookup(&cfg, provider, model, "any")
                .unwrap_or_else(|| panic!("{provider}/{model} is unpriced"));
            assert_eq!(
                (p.input_per_mtok, p.cached_input_per_mtok, p.output_per_mtok),
                (input, cached, output),
                "{provider}/{model}"
            );
        }
    }

    #[test]
    fn sol_is_priced_at_its_list_rate_not_the_expired_promo() {
        let cfg = empty_cfg();
        let sol = lookup(&cfg, "openai", "gpt-5.6-sol", "any").unwrap();
        assert_eq!(sol.input_per_mtok, 5.0);
        assert_eq!(sol.cached_input_per_mtok, Some(0.5));
        assert_eq!(sol.output_per_mtok, 30.0);
    }

    /// The report's acceptance pair: a gpt-5.6-sol call with 100,000 cache
    /// reads, 100,000 cache writes (50,000 at each lifetime) and 10,000
    /// output, at 272,000 vs 272,001 total input.
    #[test]
    fn sol_long_context_boundary_pair_prices_the_whole_request_at_its_tier() {
        let sol = lookup(&empty_cfg(), "openai-codex", "gpt-5.6-sol", "any").unwrap();
        let call = |input| crate::CallTokens {
            input,
            output: 10_000,
            cached: 100_000,
            cache_write: 100_000,
            cache_write_long: 50_000,
        };
        let at = sol.cost_usd_call(&call(272_000));
        let above = sol.cost_usd_call(&call(272_001));
        assert!(!at.partial && !above.partial);
        assert!((at.usd - 1.64750).abs() < 1e-9, "{}", at.usd);
        assert!((above.usd - 3.14501).abs() < 1e-9, "{}", above.usd);
    }

    #[test]
    fn long_context_boundary_is_builtin_and_config_independent() {
        assert_eq!(
            long_context_boundary("openai-codex", "gpt-5.6-sol"),
            Some(272_000)
        );
        assert_eq!(
            long_context_boundary("openai", "gpt-6-astra"),
            Some(272_000)
        );
        // A dated snapshot and a context tag resolve like `lookup`.
        assert_eq!(
            long_context_boundary("openai", "gpt-5.6-terra-2026-10-01"),
            Some(272_000)
        );
        // A named account (its kind lives in config) finds the one vendor
        // whose table lists the model.
        assert_eq!(
            long_context_boundary("openai-oracle", "gpt-5.6-luna"),
            Some(272_000)
        );
        assert_eq!(long_context_boundary("openai", "gpt-5.6-cyber"), None);
        assert_eq!(long_context_boundary("anthropic", "claude-opus-5-5"), None);
        assert_eq!(
            long_context_boundary("anthropic", "claude-haiku-5-5"),
            Some(100_000)
        );
        assert_eq!(
            long_context_boundary("gemini", "gemini-3.1-pro-preview"),
            Some(200_000)
        );
        assert_eq!(long_context_boundary("openai", "no-such-model"), None);
    }

    #[test]
    fn anthropic_compact_date_snapshot_resolves_to_base_price() {
        // Anthropic snapshots use `-YYYYMMDD` (no dashes), unlike OpenAI's
        // `-YYYY-MM-DD`. Both must strip.
        let cfg = empty_cfg();
        let p = lookup(&cfg, "anthropic", "claude-opus-4-1-20250805", "any").unwrap();
        assert_eq!(p.input_per_mtok, 15.0);

        let h = lookup(&cfg, "anthropic", "claude-3-5-haiku-20241022", "any").unwrap();
        assert_eq!(h.input_per_mtok, 0.80);
        assert_eq!(h.output_per_mtok, 4.0);

        let s = lookup(&cfg, "anthropic", "claude-haiku-4-5-20251001", "any").unwrap();
        assert_eq!(s.input_per_mtok, 1.0);
    }

    #[test]
    fn strip_date_suffix_strips_compact_yyyymmdd() {
        assert_eq!(
            strip_date_suffix("claude-opus-4-1-20250805"),
            "claude-opus-4-1"
        );
        assert_eq!(
            strip_date_suffix("claude-3-5-sonnet-20241022"),
            "claude-3-5-sonnet"
        );
        // Seven or nine digits are not a date; leave them alone.
        assert_eq!(strip_date_suffix("foo-2025080"), "foo-2025080");
        assert_eq!(strip_date_suffix("foo-202508051"), "foo-202508051");
        // A trailing `-12-2025` (Gemini preview naming) is not YYYYMMDD.
        assert_eq!(
            strip_date_suffix("gemini-2.5-flash-native-audio-preview-12-2025"),
            "gemini-2.5-flash-native-audio-preview-12-2025"
        );
    }

    #[test]
    fn gemini_refreshed_rates_from_builtin() {
        // Per ai.google.dev/gemini-api/docs/pricing (reviewed 2026-09-04),
        // paid tier, <=200k-token prompts, text modality. Read before the
        // dated changes of 2026-12-01 (2.5) and 2027-01-01 (3.8 Flash).
        let cfg = empty_cfg();
        let undated = day("2026-11-30");
        let pro = lookup_at(&cfg, "gemini", "gemini-2.5-pro", "any", undated).unwrap();
        assert_eq!(pro.input_per_mtok, 1.25);
        assert_eq!(pro.output_per_mtok, 10.0);
        assert_eq!(pro.cached_input_per_mtok, Some(0.125));

        let flash = lookup_at(&cfg, "gemini", "gemini-2.5-flash", "any", undated).unwrap();
        assert_eq!(flash.cached_input_per_mtok, Some(0.03));

        let f38 = lookup_at(&cfg, "gemini", "gemini-3.8-flash", "any", undated).unwrap();
        assert_eq!(f38.input_per_mtok, 0.75);
        assert_eq!(f38.output_per_mtok, 3.75);
        assert_eq!(f38.cached_input_per_mtok, Some(0.075));

        let pro31 = lookup(&cfg, "gemini", "gemini-3.1-pro-preview", "any").unwrap();
        assert_eq!(pro31.input_per_mtok, 2.0);
        assert_eq!(pro31.output_per_mtok, 12.0);
        assert_eq!(pro31.cached_input_per_mtok, Some(0.20));

        let lite = lookup(&cfg, "gemini", "gemini-2.5-flash-lite", "any").unwrap();
        assert_eq!(lite.input_per_mtok, 0.10);
        assert_eq!(lite.output_per_mtok, 0.40);
    }

    #[test]
    fn antigravity_provider_resolves_gemini_builtin_prices() {
        // Antigravity serves the same Gemini models through a different
        // endpoint/quota; without a table of its own it should fall back to
        // the Gemini list rates rather than render unpriced.
        let cfg = empty_cfg();
        let via_antigravity = lookup(&cfg, "antigravity", "gemini-2.5-pro", "any").unwrap();
        let via_canonical = lookup(&cfg, "google-antigravity", "gemini-2.5-pro", "any").unwrap();
        let via_gemini = lookup(&cfg, "gemini", "gemini-2.5-pro", "any").unwrap();
        assert_eq!(via_antigravity, via_gemini);
        assert_eq!(via_canonical, via_gemini);
    }

    #[test]
    fn user_antigravity_entry_wins_over_gemini_fallback() {
        // A user who prices antigravity explicitly must not be overridden
        // by the Gemini fallback.
        let mut cfg = empty_cfg();
        let mut ag = BTreeMap::new();
        ag.insert(
            "gemini-2.5-pro".into(),
            ModelPricing {
                input_per_mtok: 0.0,
                output_per_mtok: 0.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        cfg.models.insert("google-antigravity".into(), ag);
        let p = lookup(&cfg, "antigravity", "gemini-2.5-pro", "any").unwrap();
        assert_eq!(p.input_per_mtok, 0.0);
    }

    #[test]
    fn named_provider_account_resolves_builtin_via_its_kind() {
        // `[providers.openai-oracle] kind = "openai"`: runs record the
        // ACCOUNT name as the provider, which is not a vendor key. The
        // lookup must follow the account to its kind and then to the
        // canonical table key (`openai` → `openai-codex`).
        let mut cfg = empty_cfg();
        cfg.provider_kinds
            .insert("openai-oracle".into(), "openai".into());
        let p = lookup(&cfg, "openai-oracle", "gpt-5.6-cyber", "any").unwrap();
        assert_eq!(p.input_per_mtok, 12.50);
        assert_eq!(p.output_per_mtok, 75.0);

        cfg.provider_kinds
            .insert("anthropic-oracle".into(), "anthropic".into());
        let a = lookup(&cfg, "anthropic-oracle", "claude-sonnet-4-6", "any").unwrap();
        assert_eq!(a.input_per_mtok, 3.0);
    }

    #[test]
    fn user_price_keyed_on_account_name_wins_over_kind() {
        // An explicit `[pricing.openai-oracle."gpt-5.6-cyber"]` (say, a
        // negotiated rate on that account) beats the kind's list price.
        let mut cfg = empty_cfg();
        cfg.provider_kinds
            .insert("openai-oracle".into(), "openai".into());
        let mut acct = BTreeMap::new();
        acct.insert(
            "gpt-5.6-cyber".into(),
            ModelPricing {
                input_per_mtok: 1.0,
                output_per_mtok: 2.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        cfg.models.insert("openai-oracle".into(), acct);
        let p = lookup(&cfg, "openai-oracle", "gpt-5.6-cyber", "any").unwrap();
        assert_eq!(p.input_per_mtok, 1.0);
    }

    #[test]
    fn user_price_keyed_on_kind_applies_to_every_account_of_that_kind() {
        // `[pricing.openai."gpt-5.6-cyber"]` should cover `openai-oracle`
        // too — the user priced the vendor, not one account.
        let mut cfg = empty_cfg();
        cfg.provider_kinds
            .insert("openai-oracle".into(), "openai".into());
        let mut kind = BTreeMap::new();
        kind.insert(
            "gpt-5.6-cyber".into(),
            ModelPricing {
                input_per_mtok: 7.0,
                output_per_mtok: 8.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        cfg.models.insert("openai".into(), kind);
        let p = lookup(&cfg, "openai-oracle", "gpt-5.6-cyber", "any").unwrap();
        assert_eq!(p.input_per_mtok, 7.0);
    }

    #[test]
    fn unknown_account_with_no_kind_still_falls_to_agent_rung() {
        let mut cfg = empty_cfg();
        cfg.agents.insert(
            "reviewer".into(),
            ModelPricing {
                input_per_mtok: 5.0,
                output_per_mtok: 25.0,
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
                cache_write_long_per_mtok: None,
                long_context: None,
            },
        );
        let p = lookup(&cfg, "some-account", "gpt-5.6-cyber", "reviewer").unwrap();
        assert_eq!(p.input_per_mtok, 5.0);
    }

    #[test]
    fn strip_date_suffix_strips_trailing_iso_date() {
        assert_eq!(strip_date_suffix("gpt-5-2025-08-07"), "gpt-5");
        assert_eq!(strip_date_suffix("gpt-4o-mini-2024-07-18"), "gpt-4o-mini");
    }
}
